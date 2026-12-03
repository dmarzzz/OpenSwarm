//! `openswarm edge` as a process: config file in, listeners line out, a request through it, access
//! line, clean stop.

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    process::{Command, Stdio},
};

#[test]
fn edge_subcommand_serves_and_stops() {
    let dir = std::path::PathBuf::from(format!("/tmp/osw-edge-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let secret = dir.join("edge.secret");
    std::fs::write(&secret, b"cli-secret-cli-secret-cli-secret").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();

    // fake world: answers each request with the identity headers it saw
    let world = UnixListener::bind(dir.join("world.sock")).unwrap();
    std::thread::spawn(move || {
        for s in world.incoming() {
            let mut s = s.unwrap();
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && s.read(&mut b).unwrap() == 1 {
                head.push(b[0]);
            }
            let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
            let seen: Vec<&str> = text.lines().filter(|l| l.starts_with("x-openswarm-")).collect();
            let body = serde_json::json!({"seen": seen}).to_string();
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}", body.len());
        }
    });

    let sock = dir.join("sock/agent-2/edge.sock");
    let cfg = serde_json::json!({
        "auth": {"profile": "development"}, "agents": [{"agent": "agent-2", "unix": sock}],
        "world": dir.join("world.sock"),
        "secret_file": secret,
    });
    std::fs::write(dir.join("edge.json"), cfg.to_string()).unwrap();
    let access = dir.join("access.jsonl");
    let mut child = Command::new(env!("CARGO_BIN_EXE_openswarm"))
        .arg("edge")
        .arg("--config")
        .arg(dir.join("edge.json"))
        .arg("--access")
        .arg(&access)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
    assert_eq!(ready["ok"], true);
    assert_eq!(ready["listeners"][0]["agent"], "agent-2");

    let mut c = UnixStream::connect(&sock).unwrap();
    c.write_all(
        b"GET /world/rules HTTP/1.1\r\nx-openswarm-agent: agent-1\r\nconnection: close\r\n\r\n",
    )
    .unwrap();
    let mut resp = String::new();
    c.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
    let body: serde_json::Value =
        serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let seen: Vec<String> =
        body["seen"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert_eq!(seen[0], "x-openswarm-agent: agent-2");
    assert_eq!(seen[1], "x-openswarm-request: agent-2-1");
    let tag = seen[2].strip_prefix("x-openswarm-tag: ").unwrap();
    assert!(openswarm_proto::tag::verify(
        b"cli-secret-cli-secret-cli-secret",
        "agent-2",
        "agent-2-1",
        tag
    ));
    assert_eq!(seen.len(), 3);

    assert!(Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .unwrap()
        .success());
    assert!(child.wait().unwrap().success());
    assert!(!sock.exists(), "socket left behind");
    let line: openswarm_proto::Access =
        serde_json::from_str(std::fs::read_to_string(&access).unwrap().lines().next().unwrap())
            .unwrap();
    assert_eq!(
        (line.agent.as_str(), line.path.as_str(), line.status),
        ("agent-2", "/world/rules", 200)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
