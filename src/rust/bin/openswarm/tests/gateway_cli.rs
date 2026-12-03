//! `openswarm gateway` as a process: mock mode on a unix socket, edge-tagged calls, spend.jsonl,
//! key hygiene.

use std::{
    io::{Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const KEY: &str = "sk-cli-test-NEVER-PRINTED";
const SECRET: &str = "cli-edge-secret-0123";

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn call(sock: &Path, agent: &str, request: &str, tag: &str, path: &str, body: &str) -> String {
    let mut s = UnixStream::connect(sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nhost: gw\r\nconnection: close\r\ncontent-type: application/json\r\n\
         x-openswarm-agent: {agent}\r\nx-openswarm-request: {request}\r\nx-openswarm-tag: {tag}\r\n\
         content-length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn gateway_process_serves_mock_and_books_spend() {
    let dir = std::env::temp_dir().join(format!("osgw-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let (sock, spend, cfg, key, secret) = (
        dir.join("gw.sock"),
        dir.join("spend.jsonl"),
        dir.join("gateway.json"),
        dir.join("key"),
        dir.join("edge.secret"),
    );
    std::fs::write(&key, KEY).unwrap();
    // The gateway's dev secrets policy: an own-uid key file, 0600 or stricter
    // (docs/RUST_ACCOUNTING.md).
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&secret, format!("{SECRET}\n")).unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&cfg, format!(r#"{{"mode":"mock","key_file":"{}"}}"#, key.display())).unwrap();
    let mut child = Kill(
        Command::new(env!("CARGO_BIN_EXE_openswarm"))
            .args(["gateway", "--socket"])
            .arg(&sock)
            .arg("--config")
            .arg(&cfg)
            .arg("--spend")
            .arg(&spend)
            .arg("--edge-secret-file")
            .arg(&secret)
            .env("RUST_LOG", "trace")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(&sock).is_err() {
        assert!(Instant::now() < deadline, "the gateway socket did not come up");
        std::thread::yield_now();
    }

    let tag = openswarm_proto::tag::sign(SECRET.as_bytes(), "local/agent-1", "r-1");
    let ok = call(
        &sock,
        "local/agent-1",
        "r-1",
        &tag,
        "/v1/responses",
        r#"{"model":"mock","input":"go","tools":[{"type":"function","name":"bash"}]}"#,
    );
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(ok.contains("swarm view"), "{ok}");
    let bad = call(&sock, "local/agent-1", "r-2", &tag, "/v1/responses", "{}");
    assert!(bad.starts_with("HTTP/1.1 401"), "{bad}");

    // Refusal reports are queued to the ledger writer before the HTTP reply,
    // but the reply does not wait for that writer. Observe complete JSONL rows.
    let deadline = Instant::now() + Duration::from_secs(10);
    let recorded = loop {
        let text = std::fs::read_to_string(&spend).unwrap();
        if text.ends_with('\n') && text.lines().count() >= 2 {
            break text;
        }
        assert!(Instant::now() < deadline, "gateway did not record both calls: {text}");
        std::thread::sleep(Duration::from_millis(5));
    };
    let lines: Vec<serde_json::Value> =
        recorded.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        (lines[0]["agent"].as_str(), lines[0]["basis"].as_str()),
        (Some("local/agent-1"), Some("mock"))
    );
    assert_eq!(
        (lines[1]["status"].as_u64(), lines[1]["basis"].as_str()),
        (Some(401), Some("refused"))
    );

    child.0.kill().unwrap();
    let mut logs = String::new();
    child.0.stderr.take().unwrap().read_to_string(&mut logs).unwrap();
    child.0.wait().unwrap();
    assert!(logs.contains("gateway listening"), "{logs}");
    assert!(!logs.contains(KEY) && !std::fs::read_to_string(&spend).unwrap().contains(KEY));
}
