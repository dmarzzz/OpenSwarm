//! Real socket tests of the edge's auth call sites. Explicit development expectations are injected
//! into the private resolved-policy seam to test UID mismatches without granting this process root.
//! These are portable contract tests; native separation still requires distinct Linux service UIDs.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

#[cfg(not(target_os = "linux"))]
use openswarm_service_auth::AuthError;
use openswarm_service_auth::ExpectedPeer;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};

use crate::{auth::Peers, AgentListener, Edge, EdgeAuth, EdgeConfig, Limits, RootRelay};

const LIMIT: Duration = Duration::from_secs(5);
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    config: EdgeConfig,
}

impl Fixture {
    fn new() -> Self {
        let root = PathBuf::from(format!(
            "/tmp/os-edge-auth-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let secret = root.join("secret");
        fs::write(&secret, b"test-edge-secret-0123456789abcdef").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        let config = EdgeConfig {
            auth: EdgeAuth::Development {},
            agents: vec![AgentListener {
                agent: "agent-1".into(),
                unix: Some(root.join("agent/edge.sock")),
                tcp: None,
            }],
            world: root.join("world.sock"),
            gateway: None,
            secret_file: secret,
            limits: Limits::default(),
        };
        Self { root, config }
    }

    fn peers(&self) -> Peers {
        self.config.auth.resolve(self.config.gateway.is_some()).unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.root.join("agent/edge.sock")
    }

    fn access(&self) -> PathBuf {
        self.root.join("access.jsonl")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn denied_relay_is_closed_without_reading_a_request_or_sending_a_response() {
    let fixture = Fixture::new();
    let mut peers = fixture.peers();
    peers.relay = ExpectedPeer::development(peers.own_uid ^ 1).unwrap();
    let edge = Edge::start_with_peers(fixture.config.clone(), &fixture.access(), None, peers)
        .await
        .unwrap();
    let result = timeout(LIMIT, async {
        let mut stream = UnixStream::connect(fixture.socket()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        response
    })
    .await;
    edge.shutdown().await.unwrap();
    assert!(result.unwrap().is_empty());
    assert!(fs::read(fixture.access()).unwrap().is_empty());
}

#[tokio::test]
async fn impostor_upstreams_receive_no_signed_request_bytes() {
    for model_route in [false, true] {
        let mut fixture = Fixture::new();
        if model_route {
            fixture.config.gateway = Some(fixture.root.join("gateway.sock"));
        }
        let mut peers = fixture.peers();
        let wrong = ExpectedPeer::development(peers.own_uid ^ 1).unwrap();
        let upstream = if model_route {
            peers.gateway = Some(wrong);
            fixture.config.gateway.as_ref().unwrap()
        } else {
            peers.world = wrong;
            &fixture.config.world
        };
        let listener = UnixListener::bind(upstream).unwrap();
        let edge = Edge::start_with_peers(fixture.config.clone(), &fixture.access(), None, peers)
            .await
            .unwrap();
        let result = timeout(LIMIT, async {
            let server = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                stream.read_to_end(&mut bytes).await.unwrap();
                bytes
            };
            let client = async {
                let mut stream = UnixStream::connect(fixture.socket()).await.unwrap();
                let route = if model_route { "/v1/models" } else { "/world/rules" };
                let request =
                    format!("GET {route} HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n");
                stream.write_all(request.as_bytes()).await.unwrap();
                let mut reply = Vec::new();
                stream.read_to_end(&mut reply).await.unwrap();
                reply
            };
            tokio::join!(server, client)
        })
        .await;
        edge.shutdown().await.unwrap();
        let (received, reply) = result.unwrap();
        assert!(received.is_empty(), "impostor received signed request data");
        assert!(reply.starts_with(b"HTTP/1.1 502 "));
        let access: Vec<openswarm_proto::Access> = fs::read_to_string(fixture.access())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(access.len(), 1);
        assert_eq!(access[0].status, 502);
    }
}

#[tokio::test]
async fn native_policy_never_falls_back_to_current_uid_or_development() {
    let mut fixture = Fixture::new();
    let actual = fixture.peers().own_uid;
    let expected = if actual == 4000 { 4001 } else { 4000 };
    fixture.config.auth = EdgeAuth::NativeLinux {
        edge_uid: expected,
        edge_gid: expected,
        world_uid: expected + 1,
        gateway_uid: None,
        relay: RootRelay::RootHelper,
    };
    let err = Edge::start(fixture.config.clone(), &fixture.access()).await.err().unwrap();
    #[cfg(target_os = "linux")]
    assert_eq!(
        err.to_string(),
        format!("native edge UID mismatch: expected {expected}, received {actual}")
    );
    #[cfg(not(target_os = "linux"))]
    assert!(matches!(err.downcast_ref::<AuthError>(), Some(AuthError::UnsupportedPlatform { .. })));
    assert!(!fixture.access().exists());
    assert!(!fixture.socket().exists());
}

#[test]
fn native_secret_loading_never_accepts_a_development_secret() {
    let fixture = Fixture::new();
    let path = &fixture.config.secret_file;
    assert_eq!(
        crate::read_secret(path, &EdgeAuth::Development {}).unwrap(),
        b"test-edge-secret-0123456789abcdef"
    );
    let native = EdgeAuth::NativeLinux {
        edge_uid: 2002,
        edge_gid: 3002,
        world_uid: 2003,
        gateway_uid: None,
        relay: RootRelay::RootHelper,
    };
    let error = crate::read_secret(path, &native).unwrap_err();
    assert!(!error.to_string().contains("test-edge-secret"));
    let link = fixture.root.join("secret-link");
    std::os::unix::fs::symlink(path, &link).unwrap();
    assert!(crate::read_secret(&link, &native).is_err());
}
