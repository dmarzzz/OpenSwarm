//! A real agent loop on the mock model: nanocodex → a tagging bridge (the edge's part) → `openswarm
//! gateway` in mock mode. nanocodex offers its custom `exec` tool; the mock must call it in that
//! shape for the loop to run `swarm view`, then `swarm act '<stubMove>'`, then stop. Run explicitly
//! with `--ignored` and `NANOCODEX_BIN` naming the pinned client. Missing prerequisites fail this
//! test; the ordinary suite reports it ignored rather than counting an unexecuted client loop as
//! passing. This is a trusted host contract test, not guest-isolation evidence.

use std::{
    io::{Read, Write},
    net::TcpListener,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const SECRET: &str = "loop-edge-secret";
const MOVE: &str = r#"{"op":"bid","price":7}"#;

fn nanocodex() -> Option<PathBuf> {
    std::env::var_os("NANOCODEX_BIN").map(PathBuf::from)
}

struct OwnedChild(std::process::Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn capped(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).unwrap().take(1 << 20).read_to_end(&mut bytes).unwrap();
    bytes
}

/// The edge's part, minimal: each TCP connection carries one request, which gets a fresh request id
/// and its tag, and goes to the gateway's socket with `connection: close`.
fn bridge(sock: PathBuf, agent: &'static str) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    static N: AtomicU64 = AtomicU64::new(0);
    std::thread::spawn(move || {
        for client in l.incoming() {
            let Ok(mut client) = client else { continue };
            let sock = sock.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if client.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let request = format!("loop-{}", N.fetch_add(1, Ordering::Relaxed));
                let tag = openswarm_proto::tag::sign(SECRET.as_bytes(), agent, &request);
                let mut out = String::new();
                for (i, line) in head.trim_end().split("\r\n").enumerate() {
                    let lower = line.to_ascii_lowercase();
                    if i > 0 &&
                        (lower.starts_with("connection:") || lower.starts_with("x-openswarm-"))
                    {
                        continue;
                    }
                    out.push_str(line);
                    out.push_str("\r\n");
                }
                out.push_str(&format!(
                    "connection: close\r\nx-openswarm-agent: {agent}\r\nx-openswarm-request: {request}\r\n\
                     x-openswarm-tag: {tag}\r\n\r\n"
                ));
                let mut gw = UnixStream::connect(&sock).unwrap();
                gw.write_all(out.as_bytes()).unwrap();
                let (mut up_r, mut up_w) = (client.try_clone().unwrap(), gw.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut up_r, &mut up_w);
                });
                let _ = std::io::copy(&mut gw, &mut client);
                let _ = client.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    url
}

fn write_exec(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    let mut perm = std::fs::metadata(path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
    std::fs::set_permissions(path, perm).unwrap();
}

#[test]
#[ignore = "requires explicit pinned NANOCODEX_BIN; run with --ignored for mock client evidence"]
fn nanocodex_runs_the_mock_script_through_the_gateway() {
    let nc = nanocodex().expect("NANOCODEX_BIN must name the pinned executable");
    assert!(
        nc.is_absolute() && nc.is_file(),
        "NANOCODEX_BIN must be an absolute regular-file path"
    );
    let dir = std::env::temp_dir().join(format!("osgw-loop-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let (work, bin, home) = (dir.join("work"), dir.join("bin"), dir.join("home"));
    for d in [&work, &bin, &home] {
        std::fs::create_dir_all(d).unwrap();
    }
    let (sock, spend, cfg, secret, acts) = (
        dir.join("gw.sock"),
        dir.join("spend.jsonl"),
        dir.join("gateway.json"),
        dir.join("edge.secret"),
        dir.join("acts"),
    );
    std::fs::write(&secret, SECRET).unwrap();
    std::fs::set_permissions(&secret, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    std::fs::write(&cfg, r#"{"mode":"mock"}"#).unwrap();
    // The world's CLI, stubbed: a view with a stubMove; every act is recorded.
    write_exec(
        &bin.join("swarm"),
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  view) echo '{{\"t\":1,\"stubMove\":{MOVE}}}' ;;\n  act) printf '%s\\n' \"$2\" >> '{}'; echo ok ;;\n  *) exit 2 ;;\nesac\n",
            acts.display()
        ),
    );
    let gateway_log = dir.join("gateway.log");
    let mut gw = OwnedChild(
        Command::new(env!("CARGO_BIN_EXE_openswarm"))
            .args(["gateway", "--socket"])
            .arg(&sock)
            .arg("--config")
            .arg(&cfg)
            .arg("--spend")
            .arg(&spend)
            .arg("--edge-secret-file")
            .arg(&secret)
            .stderr(Stdio::from(std::fs::File::create(&gateway_log).unwrap()))
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(&sock).is_err() {
        assert!(Instant::now() < deadline, "the gateway socket did not come up");
        assert!(
            gw.0.try_wait().unwrap().is_none(),
            "gateway exited: {}",
            String::from_utf8_lossy(&capped(&gateway_log))
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let url = bridge(sock, "local/nc-1");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let stdout_path = dir.join("client.stdout");
    let stderr_path = dir.join("client.stderr");
    let mut client = OwnedChild(
        Command::new(&nc)
            .args([
                "--local",
                "run",
                "--api-key",
                "dummy-guest-key",
                "--api-base-url",
                &format!("{url}/v1"),
            ])
            .args(["--responses-transport", "https", "--model", "gpt-6-luna", "--thinking", "low"])
            .args([
                "--mcp-defaults",
                "false",
                "--mcp-codex-config",
                "false",
                "--browser=none",
                "--image-generation",
                "false",
            ])
            .args([
                "--subagents",
                "false",
                "--web-search",
                "false",
                "--rollouts",
                "false",
                "--memory",
                "false",
            ])
            .args(["--store-responses", "false", "--cwd"])
            .arg(&work)
            .arg("Play one move in the world with the swarm CLI.")
            .current_dir(&work)
            .env("HOME", &home)
            .env("NANOCODEX_DIR", home.join(".nanocodex"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("NANOCODEX_COMPUTER", "none")
            .env("NO_COLOR", "1")
            .env("PATH", &path)
            .stdout(Stdio::from(std::fs::File::create(&stdout_path).unwrap()))
            .stderr(Stdio::from(std::fs::File::create(&stderr_path).unwrap()))
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = client.0.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            client.0.kill().unwrap();
            break client.0.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(gw);
    let stdout = capped(&stdout_path);
    let report = format!(
        "nanocodex exit {:?}\nstdout tail: {}\nstderr: {}\ngateway: {}",
        status.code(),
        String::from_utf8_lossy(&stdout[stdout.len().saturating_sub(2000)..]),
        String::from_utf8_lossy(&capped(&stderr_path)),
        String::from_utf8_lossy(&capped(&gateway_log))
    );
    assert!(
        !timed_out && status.success(),
        "timed_out={timed_out}; retained evidence {}\n{report}",
        dir.display()
    );
    let played = std::fs::read_to_string(&acts).unwrap_or_default();
    assert_eq!(played, format!("{MOVE}\n"), "the agent played the stubMove exactly once\n{report}");
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&spend)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(lines.len() >= 3, "view, act, final: {lines:?}");
    for l in &lines {
        assert_eq!(
            (l["agent"].as_str(), l["basis"].as_str(), l["status"].as_u64()),
            (Some("local/nc-1"), Some("mock"), Some(200))
        );
        assert!(l.get("usd").is_none() && l.get("nusd").is_none());
    }
    eprintln!("nanocodex loop: {} mock calls, played {}", lines.len(), played.trim());
    std::fs::remove_dir_all(&dir).unwrap();
}
