//! Actual Unix sockets under one test UID prove the credential-check contract, not native service
//! isolation. The mandatory Linux campaign must additionally exercise real distinct role UIDs.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use openswarm_service_auth::{authorize, connect_checked, AuthError, ExpectedPeer, PeerProfile};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::{timeout, Instant},
};

const LIMIT: Duration = Duration::from_secs(5);
static NEXT: AtomicU64 = AtomicU64::new(0);

struct SocketPath(PathBuf);

impl SocketPath {
    fn new() -> Self {
        // /tmp is intentionally short enough for Darwin's sockaddr_un. The directory is unique and
        // create_dir refuses collisions; no stale directory is adopted or recursively overwritten.
        let dir = PathBuf::from(format!(
            "/tmp/os-auth-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir.join("s"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_dir(self.0.parent().unwrap());
    }
}

fn own_uid() -> u32 {
    let (first, second) = UnixStream::pair().unwrap();
    let uid = first.peer_cred().unwrap().uid();
    assert_eq!(second.peer_cred().unwrap().uid(), uid);
    uid
}

#[tokio::test]
async fn both_sides_authenticate_before_an_exchange() {
    let path = SocketPath::new();
    let listener = UnixListener::bind(path.path()).unwrap();
    let expected = ExpectedPeer::development_current().unwrap();
    assert_eq!(expected.uid(), own_uid());
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let peer = authorize(&stream, expected).unwrap();
        assert_eq!(peer.uid(), expected.uid());
        assert_eq!(peer.profile(), PeerProfile::DevelopmentUnix);
        let mut request = [0; 4];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"ping");
        stream.write_all(b"pong").await.unwrap();
    };
    let client = async {
        let mut stream =
            connect_checked(path.path(), expected, Instant::now() + LIMIT).await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut response = [0; 4];
        stream.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"pong");
    };
    timeout(LIMIT, async { tokio::join!(server, client) }).await.unwrap();
}

#[tokio::test]
async fn wrong_client_uid_is_refused_before_request_or_response_bytes() {
    let path = SocketPath::new();
    let listener = UnixListener::bind(path.path()).unwrap();
    let actual = own_uid();
    let expected = ExpectedPeer::development(actual ^ 1).unwrap();
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        assert!(
            matches!(authorize(&stream, expected), Err(AuthError::PeerUidMismatch { expected: want, actual: got })
            if want == expected.uid() && got == actual)
        );
        // Do not read a request or send a protocol response to an unauthorized connection.
        drop(stream);
    };
    let client = async {
        let mut stream = UnixStream::connect(path.path()).await.unwrap();
        // The server must refuse even if the client sends no HTTP header or request frame.
        let mut response = [0; 1];
        assert_eq!(stream.read(&mut response).await.unwrap(), 0);
    };
    timeout(LIMIT, async { tokio::join!(server, client) }).await.unwrap();
}

#[tokio::test]
async fn impostor_server_receives_no_application_bytes() {
    let path = SocketPath::new();
    let listener = UnixListener::bind(path.path()).unwrap();
    let actual = own_uid();
    let expected = ExpectedPeer::development(actual ^ 1).unwrap();
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    };
    let client = async {
        assert!(matches!(connect_checked(path.path(), expected, Instant::now() + LIMIT).await,
            Err(AuthError::PeerUidMismatch { expected: want, actual: got })
            if want == expected.uid() && got == actual));
    };
    timeout(LIMIT, async { tokio::join!(server, client) }).await.unwrap();
}

#[tokio::test]
async fn expired_deadline_does_not_connect_and_transport_errors_remain_typed() {
    let path = SocketPath::new();
    let expected = ExpectedPeer::development(own_uid()).unwrap();
    assert!(matches!(
        connect_checked(path.path(), expected, Instant::now()).await,
        Err(AuthError::DeadlineElapsed)
    ));
    assert!(
        matches!(connect_checked(path.path(), expected, Instant::now() + LIMIT).await, Err(AuthError::Connect { source })
        if source.kind() == std::io::ErrorKind::NotFound)
    );
}

#[test]
fn current_development_identity_requires_runtime() {
    assert!(matches!(ExpectedPeer::development_current(), Err(AuthError::MissingRuntime)));
}
