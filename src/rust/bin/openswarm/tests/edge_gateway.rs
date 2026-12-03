//! `openswarm edge` in front of `openswarm gateway`, both as processes sharing one
//! newline-terminated secret file: the gateway accepts the edge's tags, so a guest's `/v1/*` call
//! is served and booked to the socket's agent.

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn edge_tags_verify_at_the_gateway() {
    let dir = std::path::PathBuf::from(format!("/tmp/osw-edge-gw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let secret = dir.join("edge.secret");
    // How secrets are usually written: with a trailing newline. Both sides must key the tag with
    // the trimmed bytes.
    std::fs::write(&secret, "edge-gateway-shared-secret\n").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (gw_sock, key, gw_cfg, spend) =
        (dir.join("gw.sock"), dir.join("key"), dir.join("gateway.json"), dir.join("spend.jsonl"));
    std::fs::write(&key, "sk-unused-in-mock-mode").unwrap();
    // The gateway's dev secrets policy: an own-uid key file, 0600 or stricter
    // (docs/RUST_ACCOUNTING.md).
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&gw_cfg, format!(r#"{{"mode":"mock","key_file":"{}"}}"#, key.display()))
        .unwrap();
    let _gateway = Kill(
        Command::new(env!("CARGO_BIN_EXE_openswarm"))
            .args(["gateway", "--socket"])
            .arg(&gw_sock)
            .arg("--config")
            .arg(&gw_cfg)
            .arg("--spend")
            .arg(&spend)
            .arg("--edge-secret-file")
            .arg(&secret)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(&gw_sock).is_err() {
        assert!(Instant::now() < deadline, "the gateway socket did not come up");
        std::thread::yield_now();
    }

    let sock = dir.join("sock/agent-1/edge.sock");
    let cfg = serde_json::json!({
        "auth": {"profile": "development"}, "agents": [{"agent": "agent-1", "unix": sock}],
        "world": dir.join("world.sock"),
        "gateway": gw_sock,
        "secret_file": secret,
    });
    std::fs::write(dir.join("edge.json"), cfg.to_string()).unwrap();
    let mut edge = Kill(
        Command::new(env!("CARGO_BIN_EXE_openswarm"))
            .arg("edge")
            .arg("--config")
            .arg(dir.join("edge.json"))
            .arg("--access")
            .arg(dir.join("access.jsonl"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut ready = String::new();
    BufReader::new(edge.0.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    assert!(ready.contains(r#""ok":true"#), "{ready}");

    let body = r#"{"model":"mock","input":"go","tools":[{"type":"function","name":"bash"}]}"#;
    let mut c = UnixStream::connect(&sock).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        c,
        "POST /v1/responses HTTP/1.1\r\nhost: edge\r\nconnection: close\r\ncontent-type: application/json\r\n\
         authorization: Bearer dummy\r\nx-openswarm-agent: agent-9\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut resp = String::new();
    c.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains("swarm view"), "{resp}");

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&spend)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(
        (lines[0]["agent"].as_str(), lines[0]["status"].as_u64()),
        (Some("agent-1"), Some(200))
    );
    assert_eq!(lines[0]["request"].as_str(), Some("agent-1-1"));
    std::fs::remove_dir_all(&dir).unwrap();
}
