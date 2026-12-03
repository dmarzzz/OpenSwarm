//! `openswarm bench [--quick] [--out bench.json]`: measures the SPEC §6 targets on this machine and
//! writes one JSON file, the one an optimiser tunes against. Every field, its unit, its
//! direction and how it is measured are in `docs/BENCHMARKS.md`. Each measurement starts the real
//! host processes (`openswarm world`, `edge`, `gateway`, `run`) from this same binary in a scratch
//! directory under /tmp, and stops and removes all of it afterwards. A measurement that cannot run
//! here is `null` with its reason in `skipped`; one that fails is `null` with the error.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};

/// Every field `bench.json` has at the top level: (name, unit, better). Documented in
/// docs/BENCHMARKS.md.
pub const FIELDS: &[(&str, &str, &str)] = &[
    ("edge_act_rtt_us_p50", "us", "lower"),
    ("edge_act_rtt_us_p99", "us", "lower"),
    ("world_actions_per_s", "actions/s", "higher"),
    ("world_actions_per_s_python", "actions/s", "higher"),
    ("gateway_added_latency_us_p50", "us", "lower"),
    ("gateway_added_latency_us_p99", "us", "lower"),
    ("apple_cold_start_ms_p50", "ms", "lower"),
    ("apple_cold_start_ms_max", "ms", "lower"),
    ("apple_container_run_ms_p50", "ms", "lower"),
    ("apple_guest_boot_to_ready_ms_p50", "ms", "lower"),
    ("firecracker_boot_ms_p50", "ms", "lower"),
    ("guest_image_mb", "MB", "lower"),
    ("host_rss_mb_per_guest", "MiB", "lower"),
];

/// The measurement groups `--only` selects from, and the fields each one fills.
pub const GROUPS: &[(&str, &[&str])] = &[
    ("edge", &["edge_act_rtt_us_p50", "edge_act_rtt_us_p99"]),
    ("world", &["world_actions_per_s"]),
    ("python", &["world_actions_per_s_python"]),
    ("gateway", &["gateway_added_latency_us_p50", "gateway_added_latency_us_p99"]),
    (
        "apple",
        &[
            "apple_cold_start_ms_p50",
            "apple_cold_start_ms_max",
            "apple_container_run_ms_p50",
            "apple_guest_boot_to_ready_ms_p50",
            "host_rss_mb_per_guest",
        ],
    ),
    ("firecracker", &["firecracker_boot_ms_p50"]),
    ("image", &["guest_image_mb"]),
];

const EDGE_AGENTS: usize = 8;
const EDGE_PACE: Duration = Duration::from_millis(10);
const WORLD_AGENTS: usize = 200;
const APPLE_GUESTS: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// `openswarm bench`'s options.
#[derive(Debug, Clone)]
pub struct Opts {
    pub quick: bool,
    pub out: PathBuf,
    /// Only these groups (`GROUPS`); empty: all.
    pub only: Vec<String>,
    /// The guest image the apple run uses and whose size is reported.
    pub image: String,
}

/// Measurement windows: quick (< 2 min in all) or full.
#[derive(Debug, Clone, Copy)]
struct Plan {
    edge_warm: Duration,
    edge_window: Duration,
    world_warm: Duration,
    world_window: Duration,
    gateway_warm: usize,
    gateway_calls: usize,
    apple_duration_s: u64,
}

impl Plan {
    fn new(quick: bool) -> Plan {
        if quick {
            Plan {
                edge_warm: Duration::from_millis(500),
                edge_window: Duration::from_secs(3),
                world_warm: Duration::from_secs(1),
                world_window: Duration::from_secs(3),
                gateway_warm: 50,
                gateway_calls: 300,
                apple_duration_s: 5,
            }
        } else {
            Plan {
                edge_warm: Duration::from_secs(1),
                edge_window: Duration::from_secs(10),
                world_warm: Duration::from_secs(2),
                world_window: Duration::from_secs(10),
                gateway_warm: 100,
                gateway_calls: 2000,
                apple_duration_s: 10,
            }
        }
    }

    fn describe(&self) -> Value {
        json!({
            "edgeAgents": EDGE_AGENTS,
            "edgePaceMs": EDGE_PACE.as_millis() as u64,
            "edgeWarmS": self.edge_warm.as_secs_f64(),
            "edgeWindowS": self.edge_window.as_secs_f64(),
            "worldAgents": WORLD_AGENTS,
            "worldWarmS": self.world_warm.as_secs_f64(),
            "worldWindowS": self.world_window.as_secs_f64(),
            "gatewayWarmCalls": self.gateway_warm,
            "gatewayCalls": self.gateway_calls,
            "appleGuests": APPLE_GUESTS,
            "appleGameS": self.apple_duration_s,
        })
    }
}

/// What the measurements found: values, skip reasons, details.
#[derive(Default)]
struct Results {
    values: BTreeMap<&'static str, f64>,
    skipped: BTreeMap<&'static str, String>,
    detail: Map<String, Value>,
}

impl Results {
    fn set(&mut self, k: &'static str, v: f64) {
        if v.is_finite() {
            self.values.insert(k, v);
        } else {
            self.skipped.insert(k, "not a finite number".into());
        }
    }

    fn skip(&mut self, fields: &[&'static str], why: &str) {
        for f in fields {
            self.skipped.insert(f, why.to_string());
        }
    }
}

pub fn run(o: &Opts) -> Result<()> {
    for g in &o.only {
        if !GROUPS.iter().any(|(n, _)| n == g) {
            bail!(
                "--only {g:?}: one of {}",
                GROUPS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
            );
        }
    }
    let exe = std::env::current_exe().context("this binary's path")?;
    let plan = Plan::new(o.quick);
    let t0 = Instant::now();
    let mut r = Results::default();
    for (group, fields) in GROUPS {
        if !o.only.is_empty() && !o.only.iter().any(|g| g == group) {
            r.skip(fields, "not selected (--only)");
            continue;
        }
        let tg = Instant::now();
        eprintln!("bench: {group} ...");
        let res = match *group {
            "edge" => edge_rtt(&exe, &plan, &mut r),
            "world" => world_native(&exe, &plan, &mut r),
            "python" => world_python(&exe, &plan, &mut r),
            "gateway" => gateway_latency(&exe, &plan, &mut r),
            "apple" => apple(&exe, &plan, &o.image, &mut r),
            "firecracker" => firecracker(&mut r),
            "image" => image_size(&o.image, &mut r),
            _ => unreachable!("GROUPS"),
        };
        if let Err(e) = res {
            eprintln!("bench: {group} failed: {e:#}");
            r.skip(fields, &format!("failed: {e:#}"));
        }
        eprintln!("bench: {group} took {:.1} s", tg.elapsed().as_secs_f64());
    }
    r.detail.insert("wallS".into(), json!((t0.elapsed().as_secs_f64() * 10.0).round() / 10.0));
    r.detail.insert("plan".into(), plan.describe());
    let doc = document(&r, o.quick, machine());
    let text = serde_json::to_string_pretty(&doc)? + "\n";
    std::fs::write(&o.out, text).with_context(|| format!("write {}", o.out.display()))?;
    eprintln!("bench: wrote {} in {:.1} s", o.out.display(), t0.elapsed().as_secs_f64());
    Ok(())
}

/// The whole `bench.json`: every field (null when skipped), units, skip reasons, the machine,
/// versions, time.
fn document(r: &Results, quick: bool, machine: Value) -> Value {
    let mut doc = Map::new();
    let mut units = Map::new();
    let mut skipped = Map::new();
    for (k, unit, better) in FIELDS {
        let v = r.values.get(k).map_or(Value::Null, |v| json!((v * 100.0).round() / 100.0));
        if v.is_null() {
            let why = r.skipped.get(k).cloned().unwrap_or_else(|| "not measured".into());
            skipped.insert((*k).into(), json!(why));
        }
        doc.insert((*k).into(), v);
        units.insert((*k).into(), json!({"unit": unit, "better": better}));
    }
    doc.insert("units".into(), Value::Object(units));
    doc.insert("skipped".into(), Value::Object(skipped));
    doc.insert("detail".into(), Value::Object(r.detail.clone()));
    doc.insert("machine".into(), machine);
    doc.insert("quick".into(), json!(quick));
    doc.insert(
        "openswarm".into(),
        json!({"version": env!("CARGO_PKG_VERSION"), "commit": env!("OPENSWARM_COMMIT")}),
    );
    doc.insert("atMs".into(), json!(now_ms()));
    Value::Object(doc)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The `q` quantile (0..=1) of sorted samples, nearest rank on `(n - 1) * q`.
pub fn quantile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() || !(0.0..=1.0).contains(&q) {
        return None;
    }
    Some(sorted[((sorted.len() - 1) as f64 * q).round() as usize])
}

fn sorted(mut v: Vec<f64>) -> Vec<f64> {
    v.sort_by(f64::total_cmp);
    v
}

// ---------------------------------------------------------------------------------------------------------------------
// host processes and scratch

/// A scratch directory under /tmp (short: unix socket paths are capped at 104 bytes on macOS), mode
/// 0700, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(what: &str) -> Result<Scratch> {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = PathBuf::from(format!(
            "/tmp/osb-{}-{what}{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&p)
            .with_context(|| format!("mkdir {}", p.display()))?;
        Ok(Scratch(p))
    }

    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }

    /// A fresh random edge secret (hex), 0600. Returns its bytes as the readers see them.
    fn secret(&self) -> Result<(PathBuf, Vec<u8>)> {
        let mut raw = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
        let s = hex::encode(raw);
        let p = self.join("edge.secret");
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&p)?
            .write_all(s.as_bytes())?;
        Ok((p, s.into_bytes()))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A host process this bench started: stdout piped (its first line is the ready line), stderr to a
/// log in the scratch directory. SIGTERM then SIGKILL on drop.
struct Proc {
    name: String,
    child: Child,
    first: mpsc::Receiver<String>,
    log: PathBuf,
}

impl Proc {
    fn spawn(name: &str, exe: &Path, args: &[String], log: PathBuf) -> Result<Proc> {
        let err = std::fs::File::create(&log)?;
        let mut child = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(err))
            .spawn()
            .with_context(|| format!("start openswarm {name}"))?;
        let out = child.stdout.take().context("stdout")?;
        let (tx, first) = mpsc::channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(out);
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            let _ = tx.send(line);
            let _ = std::io::copy(&mut r, &mut std::io::sink());
        });
        Ok(Proc { name: name.into(), child, first, log })
    }

    /// The ready line (`{"ok":true,…}`) within `limit`.
    fn ready(&mut self, limit: Duration) -> Result<Value> {
        let line = self.first.recv_timeout(limit).map_err(|_| {
            anyhow!("{} was not ready within {} s{}", self.name, limit.as_secs(), self.log_tail())
        })?;
        if line.is_empty() {
            bail!("{} exited before it was ready{}", self.name, self.log_tail());
        }
        let v: Value = serde_json::from_str(&line)
            .with_context(|| format!("{}'s ready line {line:?}", self.name))?;
        if v["ok"] != true {
            bail!("{} said {line}", self.name);
        }
        Ok(v)
    }

    fn log_tail(&self) -> String {
        let s = std::fs::read_to_string(&self.log).unwrap_or_default();
        let tail: Vec<&str> = s.lines().rev().take(5).collect();
        if tail.is_empty() {
            String::new()
        } else {
            format!(": {}", tail.into_iter().rev().collect::<Vec<_>>().join(" | "))
        }
    }

    fn alive(&mut self) -> Result<()> {
        match self.child.try_wait()? {
            None => Ok(()),
            Some(st) => bail!("{} exited ({st}){}", self.name, self.log_tail()),
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        stop_child(&mut self.child, Duration::from_secs(15));
    }
}

/// SIGTERM (a graceful stop: the world server stops its world program), then SIGKILL after `grace`.
fn stop_child(child: &mut Child, grace: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
    let until = Instant::now() + grace;
    while Instant::now() < until {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn s(p: &Path) -> String {
    p.display().to_string()
}

// ---------------------------------------------------------------------------------------------------------------------
// HTTP/1.1 over a stream: just enough for our own servers' replies

/// Read one response: (status, body). Bodies framed by `content-length` or chunked.
fn read_response<R: BufRead>(r: &mut R) -> Result<(u16, Vec<u8>)> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        bail!("connection closed before a reply");
    }
    let status: u16 = line
        .get(9..12)
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("status line {line:?}"))?;
    let (mut len, mut chunked) = (None, false);
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            bail!("connection closed in the head");
        }
        if line == "\r\n" {
            break;
        }
        let l = line.to_ascii_lowercase();
        if let Some(v) = l.strip_prefix("content-length:") {
            len = Some(v.trim().parse::<usize>()?);
        } else if l.starts_with("transfer-encoding:") && l.contains("chunked") {
            chunked = true;
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            line.clear();
            r.read_line(&mut line)?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or(""), 16)
                .with_context(|| format!("chunk size {line:?}"))?;
            if size == 0 {
                loop {
                    line.clear();
                    if r.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                }
                break;
            }
            let at = body.len();
            body.resize(at + size + 2, 0);
            r.read_exact(&mut body[at..])?;
            body.truncate(at + size);
            if body.len() > 16 << 20 {
                bail!("body over 16 MiB");
            }
        }
    } else if let Some(n) = len {
        if n > 16 << 20 {
            bail!("body over 16 MiB");
        }
        body.resize(n, 0);
        r.read_exact(&mut body)?;
    } else {
        r.take(16 << 20).read_to_end(&mut body)?;
    }
    Ok((status, body))
}

fn request(method: &str, path: &str, headers: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nhost: openswarm\r\n{headers}content-length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The headers the edge adds: agent, request id, HMAC tag.
fn signed(secret: &[u8], agent: &str, n: u64) -> String {
    let id = format!("{agent}-{n}");
    let t = openswarm_proto::tag::sign(secret, agent, &id);
    format!("x-openswarm-agent: {agent}\r\nx-openswarm-request: {id}\r\nx-openswarm-tag: {t}\r\n")
}

fn unix(p: &Path) -> Result<UnixStream> {
    let s = UnixStream::connect(p).with_context(|| format!("connect {}", p.display()))?;
    s.set_read_timeout(Some(IO_TIMEOUT))?;
    s.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(s)
}

// ---------------------------------------------------------------------------------------------------------------------
// the world server

struct World {
    proc: Proc,
    sock: PathBuf,
    secret: Vec<u8>,
    secret_file: PathBuf,
}

/// `openswarm world` with an echo world (`--native echo` or `--program <argv>`), `agents` agents
/// and a budget no closed loop reaches; opened.
fn start_world(exe: &Path, dir: &Scratch, agents: usize, world: &[String]) -> Result<World> {
    let budget = json!({"actions": 1_000_000, "perSecond": 100_000, "burst": 100_000});
    let config = json!({"task": "echo", "agents": agents, "durationS": 600, "budget": budget});
    std::fs::write(dir.join("world.json"), config.to_string())?;
    let (secret_file, secret) = dir.secret()?;
    let (sock, ctl) = (dir.join("w.sock"), dir.join("c.sock"));
    let mut args = vec![
        "world".into(),
        "--config".into(),
        s(&dir.join("world.json")),
        "--socket".into(),
        s(&sock),
        "--control".into(),
        s(&ctl),
        "--observer".into(),
        "127.0.0.1:0".into(),
        "--out".into(),
        s(&dir.join("run")),
        "--edge-secret-file".into(),
        s(&secret_file),
    ];
    args.extend(world.iter().cloned());
    let mut proc = Proc::spawn("world", exe, &args, dir.join("world.log"))?;
    proc.ready(Duration::from_secs(120))?;
    let mut c = BufReader::new(unix(&ctl)?);
    c.get_mut()
        .write_all(request("POST", "/control/open", "connection: close\r\n", "").as_bytes())?;
    let (status, body) = read_response(&mut c)?;
    if status != 200 {
        bail!("/control/open: {status} {}", String::from_utf8_lossy(&body));
    }
    Ok(World { proc, sock, secret, secret_file })
}

/// One `ping` act on a kept-alive connection; the reply must be 200.
fn act<S: Read + Write>(c: &mut BufReader<S>, headers: &str, x: u64) -> Result<()> {
    let body = format!(r#"{{"a":"ping","x":{x}}}"#);
    c.get_mut().write_all(request("POST", "/world/act", headers, &body).as_bytes())?;
    let (status, b) = read_response(c)?;
    if status != 200 || !b.windows(9).any(|w| w == br#""ok":true"#) {
        bail!("act: {status} {}", String::from_utf8_lossy(&b));
    }
    Ok(())
}

/// Closed loop: `agents` agents each act as fast as replies come, straight to the world socket with
/// valid tags, for `warm` (not counted) then `window`. Actions completed per second in the window.
fn throughput(w: &World, agents: usize, warm: Duration, window: Duration) -> Result<(f64, u64)> {
    let done = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let err: Arc<Mutex<Option<String>>> = Arc::default();
    let threads: Vec<_> = (1..=agents)
        .map(|i| {
            let (sock, secret) = (w.sock.clone(), w.secret.clone());
            let (done, stop, err) = (done.clone(), stop.clone(), err.clone());
            std::thread::spawn(move || {
                let agent = format!("agent-{i}");
                let run = || -> Result<()> {
                    // 200 connects at once can overflow the listen backlog (ECONNREFUSED on macOS):
                    // back off, retry
                    let mut tries = 0u64;
                    let s = loop {
                        match unix(&sock) {
                            Ok(s) => break s,
                            Err(_) if tries < 50 => tries += 1,
                            Err(e) => return Err(e),
                        }
                        std::thread::sleep(Duration::from_millis(5 * tries));
                    };
                    let mut c = BufReader::new(s);
                    let mut n = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        n += 1;
                        act(&mut c, &signed(&secret, &agent, n), n)?;
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(())
                };
                if let Err(e) = run() {
                    stop.store(true, Ordering::Relaxed);
                    err.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_or_insert(format!("{agent}: {e:#}"));
                }
            })
        })
        .collect();
    std::thread::sleep(warm);
    let (c0, t0) = (done.load(Ordering::Relaxed), Instant::now());
    std::thread::sleep(window);
    let (c1, secs) = (done.load(Ordering::Relaxed), t0.elapsed().as_secs_f64());
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        let _ = t.join();
    }
    if let Some(e) = err.lock().unwrap_or_else(|p| p.into_inner()).take() {
        bail!(e);
    }
    Ok(((c1 - c0) as f64 / secs, c1 - c0))
}

fn world_native(exe: &Path, plan: &Plan, r: &mut Results) -> Result<()> {
    let dir = Scratch::new("w")?;
    let mut w = start_world(exe, &dir, WORLD_AGENTS, &["--native".into(), "echo".into()])?;
    let (rate, n) = throughput(&w, WORLD_AGENTS, plan.world_warm, plan.world_window)?;
    w.proc.alive()?;
    r.set("world_actions_per_s", rate);
    r.detail.insert("world_actions".into(), json!(n));
    Ok(())
}

fn world_python(exe: &Path, plan: &Plan, r: &mut Results) -> Result<()> {
    let hosts = openswarm_record::world::Hosts::new(crate::run::repo());
    let rec = match openswarm_record::world::resolve("echo", Path::new("."), &hosts) {
        Ok(rec) => rec,
        Err(e) => {
            r.skip(&["world_actions_per_s_python"], &format!("no Python world host: {e:#}"));
            return Ok(());
        }
    };
    let dir = Scratch::new("p")?;
    let program = serde_json::to_string(&rec.argv)?;
    let mut w = start_world(exe, &dir, WORLD_AGENTS, &["--program".into(), program])?;
    let (rate, n) = throughput(&w, WORLD_AGENTS, plan.world_warm, plan.world_window)?;
    w.proc.alive()?;
    r.set("world_actions_per_s_python", rate);
    r.detail.insert("world_actions_python".into(), json!(n));
    r.detail.insert("world_python_via".into(), json!(rec.via));
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------------
// edge + world round trip

fn edge_rtt(exe: &Path, plan: &Plan, r: &mut Results) -> Result<()> {
    let dir = Scratch::new("e")?;
    let w = start_world(exe, &dir, EDGE_AGENTS, &["--native".into(), "echo".into()])?;
    let agents: Vec<Value> = (1..=EDGE_AGENTS)
        .map(|i| json!({"agent": format!("local/agent-{i}"), "tcp": "127.0.0.1:0"}))
        .collect();
    let cfg = json!({
        "agents": agents,
        "world": w.sock,
        "secret_file": w.secret_file,
        "limits": {"rps": 100_000.0, "burst": 100_000},
    });
    std::fs::write(dir.join("edge.json"), cfg.to_string())?;
    let args = [
        "edge".into(),
        "--config".into(),
        s(&dir.join("edge.json")),
        "--access".into(),
        s(&dir.join("access.jsonl")),
    ];
    let mut edge = Proc::spawn("edge", exe, &args, dir.join("edge.log"))?;
    let ready = edge.ready(Duration::from_secs(30))?;
    let mut addrs = Vec::new();
    for l in ready["listeners"].as_array().into_iter().flatten() {
        addrs.push(l["tcp"].as_str().context("a tcp listener")?.to_string());
    }
    if addrs.len() != EDGE_AGENTS {
        bail!("edge ready line: {ready}");
    }
    let measure_from = Instant::now() + plan.edge_warm;
    let stop_at = measure_from + plan.edge_window;
    let threads: Vec<_> = addrs
        .into_iter()
        .map(|addr| {
            std::thread::spawn(move || -> Result<Vec<f64>> {
                let tcp = TcpStream::connect(&addr)?;
                tcp.set_nodelay(true)?;
                tcp.set_read_timeout(Some(IO_TIMEOUT))?;
                let mut c = BufReader::new(tcp);
                let mut lat = Vec::new();
                let mut x = 0u64;
                loop {
                    let t = Instant::now();
                    if t >= stop_at {
                        return Ok(lat);
                    }
                    x += 1;
                    // the guest sends no identity: the listener is the agent
                    act(&mut c, "", x)?;
                    if t >= measure_from {
                        lat.push(t.elapsed().as_secs_f64() * 1e6);
                    }
                    std::thread::sleep(EDGE_PACE);
                }
            })
        })
        .collect();
    let mut lat = Vec::new();
    for t in threads {
        lat.extend(t.join().map_err(|_| anyhow!("an agent thread panicked"))??);
    }
    edge.alive()?;
    let lat = sorted(lat);
    r.set("edge_act_rtt_us_p50", quantile(&lat, 0.5).context("no samples")?);
    r.set("edge_act_rtt_us_p99", quantile(&lat, 0.99).context("no samples")?);
    r.detail.insert("edge_samples".into(), json!(lat.len()));
    drop(edge);
    drop(w);
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------------
// gateway added latency

/// A fake OpenAI upstream on loopback: every `POST` gets a streamed (chunked) SSE reply of 22
/// events, each its own write. One thread per connection; keep-alive.
fn fake_upstream() -> Result<String> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = l.local_addr()?.to_string();
    let mut events = vec![json!({"type": "response.created", "response": {"id": "r"}})];
    for i in 0..20 {
        events.push(json!({"type": "response.output_text.delta", "delta": format!("token {i} ")}));
    }
    events
        .push(json!({"type": "response.completed", "response": {"usage": {"input_tokens": 10, "output_tokens": 20}}}));
    let chunks: Arc<Vec<Vec<u8>>> = Arc::new(
        events
            .iter()
            .map(|e| {
                let ev = format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap_or(""));
                format!("{:x}\r\n{ev}\r\n", ev.len()).into_bytes()
            })
            .collect(),
    );
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { return };
            let chunks = chunks.clone();
            std::thread::spawn(move || {
                let _ = c.set_nodelay(true);
                let mut r = BufReader::new(c);
                loop {
                    let mut len = 0usize;
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    loop {
                        line.clear();
                        if r.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if line == "\r\n" {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap_or(0).min(1 << 20);
                        }
                    }
                    let mut body = vec![0; len];
                    if r.read_exact(&mut body).is_err() {
                        return;
                    }
                    let w = r.get_mut();
                    let head =
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
                    if w.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    for ch in chunks.iter() {
                        if w.write_all(ch).is_err() {
                            return;
                        }
                    }
                    if w.write_all(b"0\r\n\r\n").is_err() {
                        return;
                    }
                }
            });
        }
    });
    Ok(addr)
}

/// `n` streamed calls on one kept-alive connection: request out → last byte of the stream in, in
/// microseconds.
fn calls<S: Read + Write>(
    c: &mut BufReader<S>,
    n: usize,
    headers: &dyn Fn(u64) -> String,
) -> Result<Vec<f64>> {
    let body = json!({"model": "gpt-5", "stream": true, "input": "hello"}).to_string();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let req = request(
            "POST",
            "/v1/responses",
            &format!("content-type: application/json\r\n{}", headers(i as u64)),
            &body,
        );
        let t = Instant::now();
        c.get_mut().write_all(req.as_bytes())?;
        let (status, b) = read_response(c)?;
        out.push(t.elapsed().as_secs_f64() * 1e6);
        if status != 200 || !b.ends_with(b"\n\n") {
            bail!("call {i}: {status} {}", String::from_utf8_lossy(&b));
        }
    }
    Ok(out)
}

fn gateway_latency(exe: &Path, plan: &Plan, r: &mut Results) -> Result<()> {
    let dir = Scratch::new("g")?;
    let up = fake_upstream()?;
    let (secret_file, secret) = dir.secret()?;
    let cfg = json!({"mode": "upstream", "upstream": format!("http://{up}"), "models": ["gpt-5"]});
    std::fs::write(dir.join("gateway.json"), cfg.to_string())?;
    let sock = dir.join("gw.sock");
    let args = [
        "gateway".into(),
        "--socket".into(),
        s(&sock),
        "--config".into(),
        s(&dir.join("gateway.json")),
        "--spend".into(),
        s(&dir.join("spend.jsonl")),
        "--edge-secret-file".into(),
        s(&secret_file),
    ];
    let mut gw = Proc::spawn("gateway", exe, &args, dir.join("gateway.log"))?;
    // ready when its socket answers
    let until = Instant::now() + Duration::from_secs(30);
    let via = loop {
        if let Ok(c) = unix(&sock) {
            break c;
        }
        gw.alive()?;
        if Instant::now() > until {
            bail!("the gateway's socket did not answer within 30 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let direct = TcpStream::connect(&up)?;
    direct.set_nodelay(true)?;
    direct.set_read_timeout(Some(IO_TIMEOUT))?;
    let (mut direct, mut via) = (BufReader::new(direct), BufReader::new(via));
    let none = |_: u64| String::new();
    let tagged = |i: u64| signed(&secret, "local/bench", i);
    calls(&mut direct, plan.gateway_warm, &none)?;
    calls(&mut via, plan.gateway_warm, &|i| tagged(i + 1_000_000))?;
    // interleave blocks of 100 so drift on the machine lands on both paths
    let (mut d, mut g) = (Vec::new(), Vec::new());
    let mut done = 0;
    while done < plan.gateway_calls {
        let n = (plan.gateway_calls - done).min(100);
        d.extend(calls(&mut direct, n, &none)?);
        g.extend(calls(&mut via, n, &|i| tagged(done as u64 + i))?);
        done += n;
    }
    gw.alive()?;
    let (d, g) = (sorted(d), sorted(g));
    let q = |v: &[f64], p| quantile(v, p).unwrap_or(f64::NAN);
    r.set("gateway_added_latency_us_p50", q(&g, 0.5) - q(&d, 0.5));
    r.set("gateway_added_latency_us_p99", q(&g, 0.99) - q(&d, 0.99));
    r.detail.insert(
        "gateway".into(),
        json!({"calls": done, "sseEvents": 22, "directUsP50": q(&d, 0.5), "directUsP99": q(&d, 0.99),
               "viaUsP50": q(&g, 0.5), "viaUsP99": q(&g, 0.99)}),
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------------
// apple: cold start and host memory, from a real `openswarm run`

/// Why the apple provider cannot run here, if it cannot.
fn apple_unavailable(image: &str) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return Some("not macOS".into());
    }
    let out = |args: &[&str]| -> Option<String> {
        let o = Command::new("container").args(args).stderr(Stdio::null()).output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let Some(v) = out(&["--version"]) else { return Some("no `container` CLI on PATH".into()) };
    if !v.contains("version 1.5.") {
        return Some(format!("container CLI is not 1.5.x: {}", v.trim()));
    }
    match out(&["system", "status"]) {
        Some(st) if st.contains("running") => {}
        _ => return Some("the container service is not running (`container system start`)".into()),
    }
    if out(&["image", "inspect", image]).is_none() {
        return Some(format!("image {image} is absent (`just guest`)"));
    }
    None
}

fn apple(exe: &Path, plan: &Plan, image: &str, r: &mut Results) -> Result<()> {
    let fields = GROUPS.iter().find(|(g, _)| *g == "apple").map_or(&[][..], |(_, f)| f);
    if let Some(why) = apple_unavailable(image) {
        r.skip(fields, &why);
        return Ok(());
    }
    let dir = Scratch::new("a")?;
    let runs = dir.join("runs");
    let spec = dir.join("bench-apple.toml");
    std::fs::write(
        &spec,
        format!(
            "# openswarm bench: apple cold start\nname = \"bench\"\n\n[world]\nname = \"echo\"\nseed = 1\nduration_s = {}\n\n\
             [agents]\ncount = {APPLE_GUESTS}\nclient = \"scripted\"\n\n[sandbox]\nkind = \"apple\"\ncpus = 1\n\
             memory_mib = 512\nstart_parallel = {APPLE_GUESTS}\n",
            plan.apple_duration_s
        ),
    )?;
    let log = dir.join("run.log");
    let mut child = Command::new(exe)
        .args([
            "run".into(),
            s(&spec),
            "--runs".into(),
            s(&runs),
            "--ready-timeout-s".into(),
            "120".into(),
        ])
        .args(["--endgame-timeout-s", "30", "--image", image])
        .env_remove("OPENSWARM_GUEST_IMAGE")
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::fs::File::create(dir.join("run.out"))?))
        .stderr(Stdio::from(std::fs::File::create(&log)?))
        .spawn()
        .context("start openswarm run")?;
    let mut guard = RunGuard { child: Some(&mut child), runs: runs.clone() };
    let res = apple_watch(&mut guard, r);
    let status = guard.finish();
    let tail = std::fs::read_to_string(&log).unwrap_or_default();
    let tail: Vec<&str> =
        tail.lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect();
    let run_dir = run_dir(&runs);
    let leftovers = run_dir.as_ref().map(|d| containers_of(d)).unwrap_or_default();
    if !leftovers.is_empty() {
        // the run's own teardown should have removed them; never leave a VM behind
        let mut args = vec!["rm".to_string(), "--force".into()];
        args.extend(leftovers.iter().cloned());
        let _ = Command::new("container")
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        r.detail.insert("apple_leftover_containers".into(), json!(leftovers));
    }
    if let Err(e) = res {
        bail!("{e:#}; the run said: {}", tail.join(" | "));
    }
    r.detail.insert("apple_image".into(), json!(image));
    r.detail.insert(
        "apple_run_exit".into(),
        json!(status.map(|s| s.to_string()).unwrap_or_else(|| "killed".into())),
    );
    if status.is_none_or(|s| !s.success()) {
        r.detail.insert("apple_run_log_tail".into(), json!(tail));
    }
    let Some(run_dir) = run_dir else { bail!("no run directory under {}", runs.display()) };
    let timings =
        std::fs::read_to_string(run_dir.join("timings.jsonl")).context("timings.jsonl")?;
    let t = Timings::parse(&timings);
    if t.ready.len() < APPLE_GUESTS {
        bail!(
            "{} of {APPLE_GUESTS} guests were ready (see the run's log: {:?})",
            t.ready.len(),
            r.detail.get("apple_run_log_tail")
        );
    }
    let ready = sorted(t.ready.values().copied().collect());
    r.set("apple_cold_start_ms_p50", quantile(&ready, 0.5).context("ready")?);
    r.set("apple_cold_start_ms_max", *ready.last().context("ready")?);
    let start = sorted(t.start.values().copied().collect());
    if let Some(v) = quantile(&start, 0.5) {
        r.set("apple_container_run_ms_p50", v);
    }
    let b2r =
        sorted(t.boot.iter().filter_map(|(a, b)| t.guest_ready.get(a).map(|g| b + g)).collect());
    if let Some(v) = quantile(&b2r, 0.5) {
        r.set("apple_guest_boot_to_ready_ms_p50", v);
    }
    let boot = sorted(t.boot.values().copied().collect());
    let gr = sorted(t.guest_ready.values().copied().collect());
    r.detail.insert(
        "apple".into(),
        json!({
            "guests": APPLE_GUESTS,
            "hostReadyMs": ready,
            "containerRunMs": start,
            "guestKernelToInitMsP50": quantile(&boot, 0.5),
            "guestInitToReadyMsP50": quantile(&gr, 0.5),
        }),
    );
    Ok(())
}

/// The child `openswarm run` and its runs directory: on any exit path the run is interrupted
/// (SIGTERM: it closes the world and tears its sandboxes down) and waited for.
struct RunGuard<'a> {
    child: Option<&'a mut Child>,
    runs: PathBuf,
}

impl RunGuard<'_> {
    fn finish(&mut self) -> Option<std::process::ExitStatus> {
        let c = self.child.take()?;
        // a normal run ends on its own: the game is short. Bound it, then interrupt.
        let until = Instant::now() + Duration::from_secs(150);
        while Instant::now() < until {
            if let Ok(Some(st)) = c.try_wait() {
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        stop_child(c, Duration::from_secs(90));
        c.try_wait().ok().flatten()
    }
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.child.take() {
            stop_child(c, Duration::from_secs(90));
        }
    }
}

/// While the run runs: wait until every guest is ready, then sample host memory of its sandboxes.
fn apple_watch(g: &mut RunGuard, r: &mut Results) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(150);
    let dir = loop {
        if let Some(c) = g.child.as_mut() &&
            let Some(st) = c.try_wait()?
        {
            bail!("openswarm run exited ({st}) before every guest was ready");
        }
        if let Some(d) = run_dir(&g.runs) &&
            let Ok(t) = std::fs::read_to_string(d.join("timings.jsonl")) &&
            Timings::parse(&t).ready.len() >= APPLE_GUESTS
        {
            break d;
        }
        if Instant::now() > until {
            bail!("not every guest was ready within 150 s");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // the world opens once every guest is ready; let the scripted agents settle into their loop
    std::thread::sleep(Duration::from_secs(2));
    match host_rss(&dir) {
        Ok((guests, vm_kib, rt_kib)) if guests > 0 => {
            let per = |k: u64| k as f64 / 1024.0 / guests as f64;
            r.set("host_rss_mb_per_guest", per(vm_kib + rt_kib));
            r.detail.insert(
                "host_rss".into(),
                json!({"guests": guests, "vmMiBPerGuest": per(vm_kib), "runtimeMiBPerGuest": per(rt_kib)}),
            );
        }
        Ok(_) => {
            r.skip(&["host_rss_mb_per_guest"], "no host process of this run's containers was found")
        }
        Err(e) => r.skip(&["host_rss_mb_per_guest"], &format!("failed: {e:#}")),
    }
    Ok(())
}

/// The run directory `openswarm run` made under `runs` (there is one).
fn run_dir(runs: &Path) -> Option<PathBuf> {
    std::fs::read_dir(runs).ok()?.flatten().map(|e| e.path()).find(|p| p.is_dir())
}

/// The names of this run's containers that `container ls -a` still lists.
fn containers_of(run_dir: &Path) -> Vec<String> {
    let Some(id) = run_dir.file_name().and_then(|n| n.to_str()) else { return Vec::new() };
    let prefix = format!("os-{id}-");
    let Ok(o) = Command::new("container").args(["ls", "-a", "-q"]).stderr(Stdio::null()).output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with(&prefix))
        .map(String::from)
        .collect()
}

/// Host memory of this run's sandboxes: (guests seen, KiB RSS of their
/// `Virtualization.VirtualMachine` XPC processes, KiB RSS of their `container-runtime-linux`
/// processes). A VM process belongs to a container when it holds a file in that container's
/// directory (`lsof`); a runtime process names the directory in its `--root`.
fn host_rss(run_dir: &Path) -> Result<(usize, u64, u64)> {
    let id = run_dir.file_name().and_then(|n| n.to_str()).context("run id")?;
    let marker = format!("/containers/os-{id}-");
    let o =
        Command::new("ps").args(["-axww", "-o", "pid=,rss=,command="]).output().context("ps")?;
    let (mut vm, mut rt) = (0u64, 0u64);
    let mut guests = std::collections::BTreeSet::new();
    for l in String::from_utf8_lossy(&o.stdout).lines() {
        let mut it = l.split_whitespace();
        let (Some(pid), Some(rss)) = (it.next(), it.next().and_then(|v| v.parse::<u64>().ok()))
        else {
            continue
        };
        let cmd: Vec<&str> = it.collect();
        let cmd = cmd.join(" ");
        if cmd.contains("container-runtime-linux") && cmd.contains(&marker) {
            rt += rss;
        } else if cmd.contains("com.apple.Virtualization.VirtualMachine") {
            let files = Command::new("lsof")
                .args(["-n", "-P", "-Fn", "-p", pid])
                .output()
                .context("lsof")?;
            let files = String::from_utf8_lossy(&files.stdout);
            if let Some(name) = files.lines().find_map(|f| {
                f.find(&marker)
                    .map(|at| f[at + marker.len()..].split('/').next().unwrap_or("").to_string())
            }) {
                vm += rss;
                guests.insert(name);
            }
        }
    }
    Ok((guests.len(), vm, rt))
}

/// `timings.jsonl`, by agent: host `start` and `ready`, guest `boot` and `ready`.
#[derive(Debug, Default)]
pub struct Timings {
    pub start: BTreeMap<String, f64>,
    pub ready: BTreeMap<String, f64>,
    pub boot: BTreeMap<String, f64>,
    pub guest_ready: BTreeMap<String, f64>,
}

impl Timings {
    pub fn parse(text: &str) -> Timings {
        let mut t = Timings::default();
        for l in text.lines() {
            let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
            let (Some(a), Some(src), Some(ph), Some(ms)) =
                (v["agent"].as_str(), v["source"].as_str(), v["phase"].as_str(), v["ms"].as_f64())
            else {
                continue;
            };
            let m = match (src, ph) {
                ("host", "start") => &mut t.start,
                ("host", "ready") => &mut t.ready,
                ("guest", "boot") => &mut t.boot,
                ("guest", "ready") => &mut t.guest_ready,
                _ => continue,
            };
            m.insert(a.to_string(), ms);
        }
        t
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// firecracker, the image, the machine

fn firecracker(r: &mut Results) -> Result<()> {
    if !cfg!(target_os = "linux") {
        r.skip(&["firecracker_boot_ms_p50"], "not Linux (firecracker needs KVM)");
        return Ok(());
    }
    if !Path::new("/dev/kvm").exists() {
        r.skip(&["firecracker_boot_ms_p50"], "no /dev/kvm");
        return Ok(());
    }
    // The firecracker provider needs root and is test-only in v0.1 (SPEC §3.1), so `openswarm run`
    // — and therefore this unprivileged bench — cannot boot a jailed VM itself. The provider's
    // own root-run journey does, and writes each VM's `host_start_to_ready_ms` to its evidence;
    // the bench reads the newest such evidence here. Produce it with: `sudo -E cargo nextest
    // run -p openswarm-sandbox --run-ignored only firecracker` (OPENSWARM_FC_KERNEL,
    // OPENSWARM_FC_DRIVES and the guest drive set; docs/SANDBOXES.md, docs/BENCHMARKS.md).
    let dir = std::env::var_os("OPENSWARM_FC_EVIDENCE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new("output/e2e/sandbox-firecracker").to_path_buf());
    match newest_evidence(&dir) {
        Some(path) => firecracker_from_evidence(&path, r),
        None => {
            r.skip(
                &["firecracker_boot_ms_p50"],
                &format!(
                    "Linux with KVM, but no firecracker provider evidence under {}; run the provider journey as root \
                     (docs/BENCHMARKS.md)",
                    dir.display()
                ),
            );
            Ok(())
        }
    }
}

/// The newest `*/evidence.json` under `dir` (the provider journey writes one per run, stamped).
fn newest_evidence(dir: &Path) -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path().join("evidence.json"))
        .filter(|p| p.is_file())
        .collect();
    found.sort();
    found.pop()
}

/// Fill `firecracker_boot_ms_p50` from a provider-journey evidence file: the p50 of every VM's host
/// start → ready.
fn firecracker_from_evidence(path: &Path, r: &mut Results) -> Result<()> {
    let v: Value =
        serde_json::from_slice(&std::fs::read(path).with_context(|| path.display().to_string())?)
            .context("evidence")?;
    let per_vm = v.get("extra").and_then(|e| e.get("per_vm")).and_then(Value::as_array);
    let Some(per_vm) = per_vm else {
        r.skip(
            &["firecracker_boot_ms_p50"],
            &format!("{}: no extra.per_vm (not a firecracker journey?)", path.display()),
        );
        return Ok(());
    };
    let host: Vec<f64> = per_vm
        .iter()
        .filter_map(|vm| vm.get("host_start_to_ready_ms").and_then(Value::as_f64))
        .collect();
    let boot_ready: Vec<f64> = per_vm
        .iter()
        .filter_map(|vm| vm.get("guest_boot_to_ready_ms").and_then(Value::as_f64))
        .collect();
    if host.is_empty() {
        r.skip(
            &["firecracker_boot_ms_p50"],
            &format!("{}: no host_start_to_ready_ms in per_vm", path.display()),
        );
        return Ok(());
    }
    let host_sorted = sorted(host.clone());
    if let Some(p50) = quantile(&host_sorted, 0.5) {
        r.set("firecracker_boot_ms_p50", p50);
    }
    r.detail.insert(
        "firecracker".into(),
        json!({
            "source": path.display().to_string(),
            "vms": host.len(),
            "host_start_to_ready_ms": host_sorted,
            "guest_boot_to_ready_ms_p50": quantile(&sorted(boot_ready), 0.5),
        }),
    );
    Ok(())
}

fn image_size(image: &str, r: &mut Results) -> Result<()> {
    if !cfg!(target_os = "macos") {
        r.skip(&["guest_image_mb"], "measured from the apple image store only (macOS)");
        return Ok(());
    }
    let o = match Command::new("container")
        .args(["image", "inspect", image])
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => {
            r.skip(&["guest_image_mb"], &format!("image {image} is not in container's store"));
            return Ok(());
        }
    };
    let v: Value = serde_json::from_slice(&o.stdout).context("container image inspect")?;
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    let size = v[0]["variants"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|x| x["platform"]["architecture"] == arch || x["config"]["architecture"] == arch)
        .and_then(|x| x["size"].as_f64())
        .context("no variant for this architecture with a size")?;
    r.set("guest_image_mb", size / 1e6);
    r.detail.insert("image".into(), json!(image));
    Ok(())
}

fn sh(cmd: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(cmd).args(args).stderr(Stdio::null()).output().ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The machine, without its hostname.
fn machine() -> Value {
    let cores = std::thread::available_parallelism().map_or(0, |n| n.get());
    let mut m = json!({"os": std::env::consts::OS, "arch": std::env::consts::ARCH, "cores": cores});
    if cfg!(target_os = "macos") {
        m["model"] = json!(sh("sysctl", &["-n", "hw.model"]));
        m["cpu"] = json!(sh("sysctl", &["-n", "machdep.cpu.brand_string"]));
        m["memoryGiB"] = json!(sh("sysctl", &["-n", "hw.memsize"])
            .and_then(|v| v.parse::<f64>().ok())
            .map(|b| b / f64::from(1u32 << 30)));
        m["osVersion"] = json!(sh("sw_vers", &["-productVersion"]).map(|v| format!("macOS {v}")));
        m["containerCli"] = json!(sh("container", &["--version"]));
    } else {
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        m["cpu"] = json!(cpuinfo.lines().find_map(|l| {
            l.strip_prefix("model name").map(|v| v.trim_start_matches([' ', '\t', ':']).to_string())
        }));
        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        m["memoryGiB"] = json!(meminfo
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<f64>().ok())
            .map(|k| k / f64::from(1u32 << 20)));
        let rel = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
        m["osVersion"] = json!(rel
            .lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|v| v.trim_matches('"').to_string()));
        m["kernel"] = json!(sh("uname", &["-r"]));
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantile_is_nearest_rank() {
        let v = sorted((1..=100).map(f64::from).collect());
        assert_eq!(quantile(&v, 0.5), Some(51.0));
        assert_eq!(quantile(&v, 0.99), Some(99.0));
        assert_eq!(quantile(&v, 0.0), Some(1.0));
        assert_eq!(quantile(&v, 1.0), Some(100.0));
        assert_eq!(quantile(&[], 0.5), None);
        assert_eq!(quantile(&[7.0], 0.99), Some(7.0));
        assert_eq!(quantile(&v, 1.5), None);
    }

    #[test]
    fn firecracker_p50_from_provider_evidence() {
        let dir = std::env::temp_dir().join(format!("osw-fc-ev-{}", std::process::id()));
        let stamped = dir.join("20261013T120000");
        std::fs::create_dir_all(&stamped).unwrap();
        let ev = json!({
            "provider": "firecracker",
            "extra": {"per_vm": [
                {"agent": "agent-1", "host_start_to_ready_ms": 2470, "guest_boot_to_ready_ms": 980},
                {"agent": "agent-2", "host_start_to_ready_ms": 2430, "guest_boot_to_ready_ms": 940},
                {"agent": "agent-3", "host_start_to_ready_ms": 2450, "guest_boot_to_ready_ms": 960},
            ]},
        });
        std::fs::write(stamped.join("evidence.json"), serde_json::to_vec(&ev).unwrap()).unwrap();
        let found = newest_evidence(&dir).expect("evidence");
        let mut r = Results::default();
        firecracker_from_evidence(&found, &mut r).unwrap();
        assert_eq!(r.values.get("firecracker_boot_ms_p50"), Some(&2450.0));
        assert_eq!(r.detail["firecracker"]["vms"], json!(3));
        assert_eq!(r.detail["firecracker"]["guest_boot_to_ready_ms_p50"], json!(960.0));
        assert!(!r.skipped.contains_key("firecracker_boot_ms_p50"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn document_has_every_field_a_unit_and_a_reason() {
        let mut r = Results::default();
        r.set("world_actions_per_s", 1234.567);
        r.skip(&["guest_image_mb"], "why not");
        let d = document(&r, true, json!({"os": "x"}));
        for (k, unit, better) in FIELDS {
            assert!(d.get(*k).is_some(), "{k}");
            assert_eq!(d["units"][k], json!({"unit": unit, "better": better}));
            assert_eq!(d[k].is_null(), d["skipped"].get(*k).is_some(), "{k}: null iff skipped");
        }
        assert_eq!(d["world_actions_per_s"], json!(1234.57));
        assert_eq!(d["skipped"]["guest_image_mb"], "why not");
        assert_eq!(d["skipped"]["edge_act_rtt_us_p50"], "not measured");
        assert_eq!(d["quick"], true);
        let every: Vec<&str> = GROUPS.iter().flat_map(|(_, f)| f.iter().copied()).collect();
        assert_eq!(every.len(), FIELDS.len(), "every field is in exactly one group");
        assert!(FIELDS.iter().all(|(k, _, _)| every.contains(k)));
    }

    #[test]
    fn timings_by_agent_and_phase() {
        let t = Timings::parse(concat!(
            r#"{"agent":"local/agent-1","source":"host","phase":"start","ms":7000}"#,
            "\n",
            r#"{"agent":"local/agent-1","source":"guest","phase":"boot","ms":300}"#,
            "\n",
            r#"{"agent":"local/agent-1","source":"guest","phase":"ready","ms":2100}"#,
            "\n",
            r#"{"agent":"local/agent-1","source":"host","phase":"ready","ms":9500}"#,
            "\nnot json\n",
            r#"{"agent":"local/agent-1","source":"guest","phase":"runner-start","ms":2200}"#,
        ));
        assert_eq!(t.start["local/agent-1"], 7000.0);
        assert_eq!(t.ready["local/agent-1"], 9500.0);
        assert_eq!(t.boot["local/agent-1"], 300.0);
        assert_eq!(t.guest_ready["local/agent-1"], 2100.0);
    }

    #[test]
    fn chunked_and_sized_replies() {
        let raw = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\nHTTP/1.1 404 Not Found\r\ncontent-length: 2\r\n\r\nno";
        let mut r = BufReader::new(&raw[..]);
        assert_eq!(read_response(&mut r).unwrap(), (200, b"abcde".to_vec()));
        assert_eq!(read_response(&mut r).unwrap(), (404, b"no".to_vec()));
        assert!(read_response(&mut r).is_err());
    }
}
