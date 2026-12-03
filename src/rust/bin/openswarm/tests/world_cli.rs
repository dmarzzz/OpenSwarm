//! `openswarm world` as a process: the agent API and MCP over its unix socket with edge tags, the
//! control socket, the observer API, the logs, and the replay guarantee (inputs.jsonl + config.json
//! through the engine's `replay` give events.jsonl and final.json exactly), with the native echo
//! world and with the Python `market` world program.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use openswarm_engine::{compare, replay, EchoWorld, World};
use openswarm_proto::{tag, Event, Input};
use openswarm_world_transport::{ProgramOptions, ProgramWorld};
use serde_json::{json, Value};

const SECRET: &str = "world-cli-secret-0123456789";

/// A running world server in a scratch dir under /tmp (short: socket paths are capped at 104 bytes
/// on macOS).
struct Server {
    child: Child,
    dir: PathBuf,
    sock: PathBuf,
    ctl: PathBuf,
    obs: String,
    out: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn market_argv() -> Vec<String> {
    let root = repo_root();
    [
        "uv",
        "run",
        "--frozen",
        "--quiet",
        "--project",
        root.to_str().unwrap(),
        "python",
        "-m",
        "openswarm.host",
        "market",
    ]
    .map(String::from)
    .to_vec()
}

fn start(config: Value, world: &[&str]) -> Server {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = PathBuf::from(format!(
        "/tmp/osw-world-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("world.json"), config.to_string()).unwrap();
    std::fs::write(dir.join("secret"), format!("{SECRET}\n")).unwrap();
    let (sock, ctl, out) = (dir.join("w.sock"), dir.join("c.sock"), dir.join("run"));
    let mut child = Command::new(env!("CARGO_BIN_EXE_openswarm"))
        .arg("world")
        .arg("--config")
        .arg(dir.join("world.json"))
        .arg("--socket")
        .arg(&sock)
        .arg("--control")
        .arg(&ctl)
        .args(["--observer", "127.0.0.1:0", "--out"])
        .arg(&out)
        .arg("--edge-secret-file")
        .arg(dir.join("secret"))
        .args(world)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let ready: Value =
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("ready line {line:?}: {e}"));
    assert_eq!(ready["ok"], true);
    let obs = ready["observer"].as_str().unwrap().to_string();
    Server { child, dir, sock, ctl, obs, out }
}

fn echo(budget: Value) -> Server {
    start(
        json!({"task": "echo", "agents": 3, "durationS": 60, "budget": budget}),
        &["--native", "echo"],
    )
}

/// One HTTP/1.1 exchange (`connection: close`): (status, headers, body).
fn exchange<S: Read + Write>(
    mut s: S,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> (u16, String, String) {
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nhost: w\r\nconnection: close\r\n{headers}content-length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no head in {raw:?}"));
    let status = head[9..12].parse().unwrap();
    (status, head.to_ascii_lowercase(), body.to_string())
}

fn unix(path: &Path) -> UnixStream {
    let s = UnixStream::connect(path).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
    s
}

fn signed(agent: &str) -> String {
    static R: AtomicU64 = AtomicU64::new(0);
    let id = format!("{agent}-{}", R.fetch_add(1, Ordering::Relaxed));
    let t = tag::sign(SECRET.as_bytes(), agent, &id);
    format!("x-openswarm-agent: {agent}\r\nx-openswarm-request: {id}\r\nx-openswarm-tag: {t}\r\n")
}

impl Server {
    /// A request from `agent` through the edge (tagged).
    fn agent(&self, agent: &str, method: &str, path: &str, body: &str) -> (u16, Value) {
        let (status, _, b) = exchange(unix(&self.sock), method, path, &signed(agent), body);
        (status, serde_json::from_str(&b).unwrap_or_else(|e| panic!("{path}: {b:?}: {e}")))
    }

    fn act(&self, agent: &str, body: Value) -> (u16, Value) {
        self.agent(agent, "POST", "/world/act", &body.to_string())
    }

    fn control(&self, method: &str, path: &str, body: &str) -> Value {
        let (status, _, b) = exchange(unix(&self.ctl), method, path, "", body);
        assert_eq!(status, 200, "{path}: {b}");
        serde_json::from_str(&b).unwrap()
    }

    fn observer(&self, path: &str) -> (u16, String) {
        let s = TcpStream::connect(&self.obs).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let (status, _, b) = exchange(s, "GET", path, "", "");
        (status, b)
    }

    fn mcp(&self, agent: &str, msg: Value) -> Value {
        let (status, b) = self.agent(agent, "POST", "/mcp", &msg.to_string());
        assert_eq!(status, 200, "{b}");
        b
    }

    /// Poll the control state until `pred` holds (10 s at most).
    fn until(&self, what: &str, pred: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if pred(&self.control("GET", "/control/state", "")) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::yield_now();
        }
    }

    fn cursor(&self) -> u64 {
        self.control("GET", "/control/state", "")["events"].as_u64().unwrap()
    }

    /// Replay the record through a fresh engine and world: it must give the recorded events and
    /// final state exactly.
    fn assert_replays(&self, world: Box<dyn World>) {
        let config: Value =
            serde_json::from_slice(&std::fs::read(self.out.join("config.json")).unwrap()).unwrap();
        assert!(
            config["clock"]["epochMs"].as_i64().unwrap() > 0,
            "config.json records the clock's epoch"
        );
        let lines = |f: &str| std::fs::read_to_string(self.out.join(f)).unwrap();
        let inputs: Vec<Input> =
            lines("inputs.jsonl").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let events: Vec<Event> =
            lines("events.jsonl").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let fin: Value = serde_json::from_str(&lines("final.json")).unwrap();
        assert!(
            inputs.len() >= 3 && events.len() >= 5,
            "a real game: {} inputs, {} events",
            inputs.len(),
            events.len()
        );
        let (got, got_final) = replay(&config, world, &inputs).unwrap();
        assert_eq!(compare(&events, &fin, &got, &got_final), None);
    }
}

#[test]
fn tags_are_required_and_checked() {
    let w = echo(json!({"actions": 50, "perSecond": 100, "burst": 100}));
    let (status, _, b) = exchange(unix(&w.sock), "GET", "/world/rules", "", "");
    assert_eq!((status, b.trim()), (401, r#"{"ok":false,"error":"missing or invalid edge tag"}"#));
    let forged = signed("agent-1")
        .replace("agent-1\r\nx-openswarm-request", "agent-2\r\nx-openswarm-request");
    assert_eq!(exchange(unix(&w.sock), "GET", "/world/rules", &forged, "").0, 401);
    let (status, b) = w.agent("agent-9", "GET", "/world/rules", "");
    assert_eq!((status, b["error"].as_str()), (403, Some("not an agent of this world")));
    assert_eq!(std::fs::metadata(&w.sock).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(&w.ctl).unwrap().permissions().mode() & 0o777, 0o600);
    // `<box>/<name>` from the edge is the short name on box `local`
    let (status, rules) = w.agent("local/agent-2", "GET", "/world/rules", "");
    assert_eq!(status, 200);
    assert!(rules["actions"]["ping"].is_string(), "{rules}");
    let (status, b) = w.act("agent-1", json!({"a": "ping", "x": 1, "pad": "x".repeat(2100)}));
    assert_eq!((status, b["error"].as_str()), (413, Some("the body is larger than 2048 bytes")));
}

#[test]
fn act_view_messages_and_hold_for_rate() {
    let w = echo(json!({"actions": 50, "perSecond": 1, "burst": 1}));
    let (status, b) = w.act("agent-1", json!({"a": "ping", "x": 1}));
    assert_eq!((status, b["ok"].as_bool()), (400, Some(false)), "refused before the open: {b}");
    let opened = w.control("POST", "/control/open", "");
    assert_eq!((opened["opened"].as_bool(), opened["state"].as_str()), (Some(true), Some("open")));

    let (status, b) = w.act("agent-1", json!({"a": "ping", "x": 7}));
    assert_eq!(
        (status, b["ok"].as_bool(), b["heldMs"].as_u64()),
        (200, Some(true), Some(0)),
        "{b}"
    );
    // the next one is early for the rate (1/s, burst 1): held until it passes, then accepted
    let t0 = Instant::now();
    let (status, b) = w.act("agent-1", json!({"a": "ping", "x": 8}));
    let took = t0.elapsed();
    assert_eq!((status, b["ok"].as_bool()), (200, Some(true)), "{b}");
    assert!(b["heldMs"].as_u64().unwrap() >= 800, "{b}");
    assert!(took >= Duration::from_millis(800), "{took:?}");
    let (status, b) = w.act("agent-1", json!({"a": "nope"}));
    assert_eq!(status, 400);
    assert!(b["error"].as_str().unwrap().contains("nope"), "{b}");

    let (status, v) = w.agent("agent-1", "GET", "/world/view?since_msg=0", "");
    assert_eq!(status, 200);
    assert_eq!((v["you"].as_str(), v["state"].as_str()), (Some("agent-1"), Some("open")), "{v}");
    assert_eq!(v["score"], json!(2.0), "{v}");
    let (status, m) = w.agent("agent-2", "GET", "/world/messages?since=0&limit=5", "");
    assert_eq!((status, m["ok"].as_bool()), (200, Some(true)), "{m}");
    assert!(m["cursor"].as_u64().unwrap() >= 5, "{m}");
    let (status, _) = w.agent("agent-2", "GET", "/world/messages?since=x", "");
    assert_eq!(status, 400);
    assert_eq!(w.agent("agent-2", "DELETE", "/world/view", "").0, 405);
    assert_eq!(w.agent("agent-2", "GET", "/world/nope", "").0, 404);
}

#[test]
fn waits_wake_on_relevant_changes_and_batch_broadcasts() {
    let w = std::sync::Arc::new(echo(json!({"actions": 50, "perSecond": 100, "burst": 100})));
    w.control("POST", "/control/open", "");

    // agent-2 waits on `mine`: agent-1's ping is not its business, so the wait runs out
    let c = w.cursor();
    let t0 = Instant::now();
    let h = {
        let w = w.clone();
        std::thread::spawn(move || {
            w.agent(
                "agent-2",
                "GET",
                &format!("/world/wait?since={c}&topics=mine&timeout_s=1.5"),
                "",
            )
        })
    };
    w.until("a parked wait", |s| s["waiters"] == 1);
    assert_eq!(w.act("agent-1", json!({"a": "ping", "x": 1})).0, 200);
    let (status, b) = h.join().unwrap();
    assert_eq!(
        (status, b["ready"].clone(), b["timedOut"].as_bool()),
        (200, json!([]), Some(true)),
        "{b}"
    );
    assert!(t0.elapsed() >= Duration::from_millis(1400));

    // its own ping wakes it at once
    let c = w.cursor();
    let h = {
        let w = w.clone();
        std::thread::spawn(move || {
            let t = Instant::now();
            (
                w.agent(
                    "agent-2",
                    "GET",
                    &format!("/world/wait?since={c}&topics=mine&timeout_s=10"),
                    "",
                ),
                t.elapsed(),
            )
        })
    };
    w.until("a parked wait", |s| s["waiters"] == 1);
    let t1 = Instant::now();
    assert_eq!(w.act("agent-2", json!({"a": "ping", "x": 2})).0, 200);
    let ((status, b), _) = h.join().unwrap();
    assert_eq!((status, b["ready"].clone()), (200, json!(["mine"])), "{b}");
    assert!(
        t1.elapsed() < Duration::from_millis(250),
        "a wake for one agent is immediate: {:?}",
        t1.elapsed()
    );
    // a wait that is already satisfied answers at once
    let (_, b) = w.agent("agent-2", "GET", &format!("/world/wait?since={c}&topics=mine"), "");
    assert_eq!(b["ready"], json!(["mine"]));

    // wakes for everyone (`board`) are batched: two in a row are delivered at least 250 ms apart
    let wait_board = |c: u64| {
        let w = w.clone();
        std::thread::spawn(move || {
            let r = w.agent(
                "agent-3",
                "GET",
                &format!("/world/wait?since={c}&topics=board&timeout_s=10"),
                "",
            );
            (r, Instant::now())
        })
    };
    let h = wait_board(w.cursor());
    w.until("a parked wait", |s| s["waiters"] == 1);
    assert_eq!(w.act("agent-1", json!({"a": "ping", "x": 3})).0, 200);
    let ((status, b), first) = h.join().unwrap();
    assert_eq!((status, b["ready"].clone()), (200, json!(["board"])), "{b}");
    let h = wait_board(b["cursor"].as_u64().unwrap());
    w.until("a parked wait", |s| s["waiters"] == 1);
    assert_eq!(w.act("agent-1", json!({"a": "ping", "x": 4})).0, 200);
    let ((status, b), second) = h.join().unwrap();
    assert_eq!((status, b["ready"].clone()), (200, json!(["board"])), "{b}");
    let gap = second - first;
    assert!(gap >= Duration::from_millis(240), "broadcasts 250 ms apart, got {gap:?}");

    // a third parked wait for one agent is refused; the close wakes everyone at once
    let parked: Vec<_> = (0..2)
        .map(|_| {
            let w = w.clone();
            std::thread::spawn(move || {
                w.agent("agent-1", "GET", "/world/wait?topics=closed&timeout_s=20", "")
            })
        })
        .collect();
    w.until("two parked waits", |s| s["waiters"] == 2);
    let (status, _, body) = exchange(
        unix(&w.sock),
        "GET",
        "/world/wait?topics=closed&timeout_s=20",
        &signed("agent-1"),
        "",
    );
    assert_eq!(status, 429, "{body}");
    assert!(body.contains("you already have 2 waits parked"), "{body}");
    let (status, b) = w.agent("agent-1", "GET", "/world/wait?topics=sky", "");
    assert_eq!(status, 400, "{b}");
    let t2 = Instant::now();
    w.control("POST", "/control/close", r#"{"why":"test over"}"#);
    for h in parked {
        let (status, b) = h.join().unwrap();
        assert_eq!(
            (status, b["ready"].clone(), b["state"].as_str()),
            (200, json!(["closed"]), Some("closed")),
            "{b}"
        );
    }
    assert!(t2.elapsed() < Duration::from_secs(2));
}

#[test]
fn retry_after_on_the_third_wait() {
    let w = echo(json!({"actions": 5, "perSecond": 1, "burst": 1}));
    let hold: Vec<UnixStream> = (0..2)
        .map(|_| {
            let mut s = unix(&w.sock);
            write!(
                s,
                "GET /world/wait?topics=open&timeout_s=20 HTTP/1.1\r\nhost: w\r\n{}content-length: 0\r\n\r\n",
                signed("agent-3")
            )
            .unwrap();
            s
        })
        .collect();
    w.until("two parked waits", |s| s["waiters"] == 2);
    let (status, head, _) = exchange(
        unix(&w.sock),
        "GET",
        "/world/wait?topics=open&timeout_s=20",
        &signed("agent-3"),
        "",
    );
    assert_eq!(status, 429);
    assert!(head.contains("retry-after: 1"), "{head}");
    drop(hold);
}

#[test]
fn mcp_lists_and_calls_tools() {
    let w = echo(json!({"actions": 50, "perSecond": 100, "burst": 100}));
    w.control("POST", "/control/open", "");
    let init = w.mcp(
        "agent-1",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18", "{init}");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    let (status, _, b) = exchange(
        unix(&w.sock),
        "POST",
        "/mcp",
        &signed("agent-1"),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );
    assert_eq!((status, b.as_str()), (202, ""));

    let list = w.mcp("agent-1", json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["rules", "view", "act", "say", "messages", "wait"]);

    let call = w.mcp(
        "agent-1",
        json!({"jsonrpc": "2.0", "id": "c", "method": "tools/call",
               "params": {"name": "act", "arguments": {"a": "ping", "x": 5}}}),
    );
    let r = &call["result"];
    assert_eq!((call["id"].as_str(), r["isError"].as_bool()), (Some("c"), Some(false)), "{call}");
    assert_eq!(r["structuredContent"]["ok"], true, "{call}");
    let text: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, r["structuredContent"]);
    let (_, v) = w.agent("agent-1", "GET", "/world/view", "");
    assert_eq!(v["score"], json!(1.0), "the MCP act counted: {v}");

    let refused = w.mcp(
        "agent-1",
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "act", "arguments": {"a": "ping"}}}),
    );
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let wait = w.mcp(
        "agent-1",
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
               "params": {"name": "wait", "arguments": {"topics": ["mine"], "since": 0, "timeout_s": 1}}}),
    );
    assert_eq!(wait["result"]["structuredContent"]["ready"], json!(["mine"]), "{wait}");
    let unknown = w.mcp(
        "agent-1",
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "rm"}}),
    );
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    let nope = w.mcp("agent-1", json!({"jsonrpc": "2.0", "id": 6, "method": "resources/list"}));
    assert_eq!(nope["error"]["code"], -32601, "{nope}");
    let (status, _, _) = exchange(unix(&w.sock), "POST", "/mcp", "", "{}");
    assert_eq!(status, 401);
}

#[test]
fn observer_streams_live_and_close_writes_final_and_replays() {
    let w = echo(json!({"actions": 50, "perSecond": 100, "burst": 100}));
    let (status, b) = w.observer("/health");
    assert_eq!(status, 200);
    let h: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((h["task"].as_str(), h["state"].as_str()), (Some("echo"), Some("waiting")));
    assert_eq!(w.observer("/final").0, 409);

    // the stream is open before anything happens; every event arrives on it as it is emitted
    let mut sse = TcpStream::connect(&w.obs).unwrap();
    sse.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(sse, "GET /events/stream HTTP/1.1\r\nhost: o\r\n\r\n").unwrap();
    let mut sse = BufReader::new(sse);
    let next_data = |sse: &mut BufReader<TcpStream>| -> Value {
        loop {
            let mut line = String::new();
            assert!(sse.read_line(&mut line).unwrap() > 0, "the stream ended");
            if let Some(d) = line.strip_prefix("data: ") {
                return serde_json::from_str(d).unwrap();
            }
        }
    };
    w.control("POST", "/control/open", "");
    assert_eq!(next_data(&mut sse)["data"]["type"], "open");
    assert_eq!(w.act("agent-2", json!({"a": "ping", "x": 42})).0, 200);
    let ping = loop {
        let e = next_data(&mut sse);
        if e["actor"] == "agent-2" && e["kind"] != "score" {
            break e;
        }
    };
    assert_eq!(ping["data"]["x"], 42, "{ping}");
    for (i, a) in ["agent-1", "agent-3", "agent-1"].iter().enumerate() {
        assert_eq!(w.act(a, json!({"a": "ping", "x": i})).0, 200);
    }
    let (status, st) = w.observer("/state");
    let st: Value = serde_json::from_str(&st).unwrap();
    assert_eq!((status, st["state"].as_str()), (200, Some("open")));
    assert_eq!(st["standings"][0]["id"], "agent-1", "{st}");
    assert!(!st.to_string().contains("since_msg") && st.get("you").is_none());
    assert_eq!(w.observer("/state").0, 200);
    let (status, _, _) = exchange(TcpStream::connect(&w.obs).unwrap(), "POST", "/events", "", "");
    assert_eq!(status, 405);

    let closed = w.control("POST", "/control/close", r#"{"why":"operator test"}"#);
    assert_eq!(
        (closed["closed"].as_bool(), closed["closeReason"].as_str()),
        (Some(true), Some("operator test"))
    );
    // final.json is written before the close answers
    let fin: Value =
        serde_json::from_slice(&std::fs::read(w.out.join("final.json")).unwrap()).unwrap();
    let (status, obs_fin) = w.observer("/final");
    assert_eq!((status, serde_json::from_str::<Value>(&obs_fin).unwrap()), (200, fin));
    assert_eq!(
        w.control("POST", "/control/close", "")["closed"],
        false,
        "a second close is a no-op"
    );
    let (status, b) = w.act("agent-1", json!({"a": "ping", "x": 1}));
    assert_eq!((status, b["error"].as_str()), (400, Some("the game is closed")));

    // the stream runs to the close event and ends; /events pages the same lines
    let mut last = Value::Null;
    loop {
        let mut line = String::new();
        if sse.read_line(&mut line).unwrap() == 0 {
            break;
        }
        if let Some(d) = line.strip_prefix("data: ") {
            last = serde_json::from_str(d).unwrap();
        }
        if last["data"]["type"] == "close" {
            break;
        }
    }
    assert_eq!(last["data"]["type"], "close", "{last}");
    let (_, all) = w.observer("/events?since=0");
    assert_eq!(all, std::fs::read_to_string(w.out.join("events.jsonl")).unwrap());
    let (_, tail) = w.observer("/events?since=3");
    assert_eq!(tail.lines().next().unwrap(), all.lines().nth(3).unwrap());
    w.assert_replays(Box::new(EchoWorld::new()));
}

#[test]
fn sigterm_closes_gracefully_with_a_final() {
    let mut w = echo(json!({"actions": 50, "perSecond": 100, "burst": 100}));
    w.control("POST", "/control/open", "");
    assert_eq!(w.act("agent-1", json!({"a": "ping", "x": 1})).0, 200);
    let pid = w.child.id().to_string();
    assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    let status = w.child.wait().unwrap();
    assert!(status.success(), "{status:?}");
    let fin: Value =
        serde_json::from_slice(&std::fs::read(w.out.join("final.json")).unwrap()).unwrap();
    assert_eq!(fin["closeReason"], "the world server was stopped", "{fin}");
    assert!(!w.sock.exists() && !w.ctl.exists(), "the sockets are removed");
    w.assert_replays(Box::new(EchoWorld::new()));
}

#[test]
fn market_world_program_serves_and_replays() {
    let argv = market_argv();
    let program = serde_json::to_string(&argv).unwrap();
    let w = start(
        json!({"task": "market", "agents": 4, "durationS": 60, "stubMoves": true}),
        &["--program", &program],
    );
    let (_, rules) = w.agent("agent-1", "GET", "/world/rules", "");
    assert_eq!(rules["task"], "market", "{rules}");
    assert!(rules["actions"]["order"].is_string(), "{rules}");
    w.control("POST", "/control/open", "");
    let (status, v) = w.agent("agent-1", "GET", "/world/view", "");
    assert_eq!(status, 200);
    assert!(v.get("stubMove").is_some(), "views carry stubMove when configured: {v}");
    assert!(v["role"].is_string(), "the world's part of the view: {v}");

    // agent-2 waits on the market; any order wakes everyone on it (batched)
    let c = w.cursor();
    let sock = w.sock.clone();
    let h = std::thread::spawn(move || {
        let (status, _, b) = exchange(
            unix(&sock),
            "GET",
            &format!("/world/wait?since={c}&topics=market&timeout_s=10"),
            &signed("agent-2"),
            "",
        );
        (status, serde_json::from_str::<Value>(&b).unwrap())
    });
    w.until("a parked wait", |s| s["waiters"] == 1);
    let mut accepted = 0;
    for (i, a) in ["agent-1", "agent-2", "agent-3", "agent-4"].iter().enumerate() {
        let (status, b) = w.act(a, json!({"a": "order", "price": 60 + 20 * i}));
        assert!(status == 200 || status == 400, "{b}");
        accepted += usize::from(b["ok"] == true);
    }
    assert!(accepted >= 1, "some order rests");
    let (status, b) = h.join().unwrap();
    assert_eq!((status, b["ready"].clone()), (200, json!(["market"])), "{b}");
    let (status, b) = w.act("agent-1", json!({"a": "order", "price": "lots"}));
    assert_eq!((status, b["ok"].as_bool()), (400, Some(false)), "{b}");
    w.control("POST", "/control/close", "");
    let opts = ProgramOptions { stderr: None, ..Default::default() };
    w.assert_replays(Box::new(ProgramWorld::spawn(&argv, opts).unwrap()));
}

/// Throughput, for evidence: 200 fake agents over keep-alive connections act in a loop for 10 s
/// against the echo world. `cargo nextest run -p openswarm --release --run-ignored only throughput
/// --no-capture` (`OSW_TP_AGENTS=8` for a smaller swarm).
#[test]
#[ignore = "a benchmark; run for evidence"]
fn throughput_echo_200_agents() {
    let agents: usize = std::env::var("OSW_TP_AGENTS").map_or(200, |v| v.parse().unwrap());
    let budget = json!({"actions": 1_000_000, "perSecond": 100_000, "burst": 100_000});
    let w = start(
        json!({"task": "echo", "agents": agents, "durationS": 120, "budget": budget}),
        &["--native", "echo"],
    );
    w.control("POST", "/control/open", "");
    let stop_at = Instant::now() + Duration::from_secs(10);
    let threads: Vec<_> = (1..=agents)
        .map(|i| {
            let sock = w.sock.clone();
            std::thread::spawn(move || {
                let agent = format!("agent-{i}");
                let mut s = BufReader::new(unix(&sock));
                let mut lat = Vec::new();
                let mut x = 0u64;
                while Instant::now() < stop_at {
                    x += 1;
                    let body = format!(r#"{{"a":"ping","x":{x}}}"#);
                    let t = Instant::now();
                    write!(
                        s.get_mut(),
                        "POST /world/act HTTP/1.1\r\nhost: w\r\n{}content-length: {}\r\n\r\n{body}",
                        signed(&agent),
                        body.len()
                    )
                    .unwrap();
                    let mut len = 0usize;
                    let mut status = String::new();
                    s.read_line(&mut status).unwrap();
                    loop {
                        let mut h = String::new();
                        s.read_line(&mut h).unwrap();
                        if h == "\r\n" {
                            break;
                        }
                        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length: ") {
                            len = v.trim().parse().unwrap();
                        }
                    }
                    let mut b = vec![0; len];
                    s.read_exact(&mut b).unwrap();
                    lat.push(t.elapsed().as_micros() as u64);
                    assert!(
                        status.starts_with("HTTP/1.1 200"),
                        "{status} {}",
                        String::from_utf8_lossy(&b)
                    );
                }
                lat
            })
        })
        .collect();
    let t0 = Instant::now();
    let mut lat: Vec<u64> = threads.into_iter().flat_map(|t| t.join().unwrap()).collect();
    let secs = t0.elapsed().as_secs_f64();
    lat.sort_unstable();
    let pct = |q: f64| lat[((q * lat.len() as f64) as usize).min(lat.len() - 1)] as f64 / 1000.0;
    let rate = lat.len() as f64 / secs;
    println!(
        "throughput: {agents} agents, {} actions in {secs:.1} s = {rate:.0} actions/s; act p50 {:.2} ms, p99 {:.2} ms",
        lat.len(),
        pct(0.5),
        pct(0.99)
    );
    let state = w.control("GET", "/control/state", "");
    println!("server: {state}");
    println!("stats.jsonl:\n{}", std::fs::read_to_string(w.out.join("stats.jsonl")).unwrap());
}

#[test]
fn time_limit_closes_the_game_and_writes_final() {
    let w = start(json!({"task": "echo", "agents": 2, "durationS": 1}), &["--native", "echo"]);
    w.control("POST", "/control/open", "");
    assert_eq!(w.act("agent-1", json!({"a": "ping", "x": 1})).0, 200);
    let deadline = Instant::now() + Duration::from_secs(10);
    let state = loop {
        let s = w.control("GET", "/control/state", "");
        if s["state"] == "closed" {
            break s;
        }
        assert!(Instant::now() < deadline, "the game did not close on its time limit: {s}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(state["closeReason"], "time limit", "{state}");
    let fin: Value =
        serde_json::from_slice(&std::fs::read(w.out.join("final.json")).unwrap()).unwrap();
    assert_eq!(
        (fin["state"].as_str(), fin["closeReason"].as_str()),
        (Some("closed"), Some("time limit")),
        "{fin}"
    );
    assert_eq!(fin["scores"], json!({"agent-1": 1, "agent-2": 0}), "{fin}");
    let (status, b) = w.observer("/final");
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_str::<Value>(&b).unwrap(), fin);
    // no close input: the time limit is a timer, which replay advances to
    let inputs = std::fs::read_to_string(w.out.join("inputs.jsonl")).unwrap();
    assert!(!inputs.contains(r#""k":"close""#), "{inputs}");
}

#[test]
fn close_answers_held_actions_at_once() {
    let w = std::sync::Arc::new(echo(json!({"actions": 50, "perSecond": 0.2, "burst": 1})));
    w.control("POST", "/control/open", "");
    assert_eq!(w.act("agent-1", json!({"a": "ping", "x": 1})).0, 200);
    // the next is ~5 s early for its rate: held
    let held = {
        let w = w.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let r = w.act("agent-1", json!({"a": "ping", "x": 2}));
            (r, t0.elapsed())
        })
    };
    w.until("one held action", |s| s["held"] == 1);
    w.control("POST", "/control/close", "");
    let ((status, b), took) = held.join().unwrap();
    assert_eq!((status, b["error"].as_str()), (400, Some("the game is closed")), "{b}");
    assert!(
        took < Duration::from_secs(3),
        "answered at the close, not when the rate passed: {took:?}"
    );
    assert_eq!(w.control("GET", "/control/state", "")["held"], 0);
}

#[test]
fn mcp_say_is_always_say() {
    let w = start(
        json!({"task": "echo", "agents": 2, "durationS": 60, "channels": {"topology": "all", "public": true}}),
        &["--native", "echo"],
    );
    w.control("POST", "/control/open", "");
    let call = w.mcp(
        "agent-1",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "say", "arguments": {"a": "ping", "x": 1, "to": "public", "text": "hi"}}}),
    );
    let r = &call["result"]["structuredContent"];
    assert!(
        r["delivered"].is_number(),
        "an `a` argument does not turn say into another action: {call}"
    );
    let (_, v) = w.agent("agent-1", "GET", "/world/view", "");
    assert_eq!(v["score"], json!(0.0), "no ping was played: {v}");
}

#[test]
fn observer_state_and_stream_cursor() {
    let w = echo(json!({"actions": 50, "perSecond": 100, "burst": 100}));
    // standings before the open: everyone 0, rank 1
    let (_, b) = w.observer("/state");
    let s: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(s["standings"][0], json!({"id": "agent-1", "score": 0.0, "rank": 1}), "{s}");
    // a cursor past the published events starts at the newest, not at a number that does not exist
    // yet
    let mut sse = TcpStream::connect(&w.obs).unwrap();
    sse.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(sse, "GET /events/stream?since=1000000 HTTP/1.1\r\nhost: o\r\n\r\n").unwrap();
    let mut sse = BufReader::new(sse);
    w.control("POST", "/control/open", "");
    let mut first_id = None;
    let mut line = String::new();
    while first_id.is_none() {
        line.clear();
        assert!(sse.read_line(&mut line).unwrap() > 0, "the stream ended");
        first_id = line.strip_prefix("id: ").map(|n| n.trim().parse::<u64>().unwrap());
    }
    assert_eq!(first_id, Some(1));
    // standings follow the score events
    assert_eq!(w.act("agent-2", json!({"a": "ping", "x": 1})).0, 200);
    assert_eq!(w.act("agent-2", json!({"a": "ping", "x": 2})).0, 200);
    let (_, b) = w.observer("/state");
    let s: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(
        s["standings"],
        json!([{"id": "agent-2", "score": 2.0, "rank": 1}, {"id": "agent-1", "score": 0.0, "rank": 2},
               {"id": "agent-3", "score": 0.0, "rank": 2}]),
        "{s}"
    );
}
