use std::path::Path;

use tokio::{net::UnixStream, time::Instant};

use crate::{AuthError, ExpectedPeer, PeerProfile};

impl ExpectedPeer {
    /// Explicitly select development auth for the current process's kernel UID.
    ///
    /// Uses a fresh Unix socket pair, without filesystem probes or unsafe code. Call inside a Tokio
    /// runtime with I/O enabled: no runtime returns [`AuthError::MissingRuntime`], while a runtime
    /// built without I/O support may panic in Tokio. This never selects a native policy.
    pub fn development_current() -> Result<Self, AuthError> {
        tokio::runtime::Handle::try_current().map_err(|_| AuthError::MissingRuntime)?;
        let (first, _second) =
            UnixStream::pair().map_err(|source| AuthError::DevelopmentSocketPair { source })?;
        let uid = first.peer_cred().map_err(|source| AuthError::PeerCredentials { source })?.uid();
        Self::development(uid)
    }
}

/// Evidence that one socket's kernel UID matched its explicit expectation at the check.
///
/// This value is informational; it cannot authenticate another socket, authorize a route, or prove
/// that application bytes have not already been consumed by the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuthenticatedPeer {
    uid: u32,
    profile: PeerProfile,
}

impl AuthenticatedPeer {
    /// Verified kernel UID.
    pub fn uid(self) -> u32 {
        self.uid
    }

    /// Explicit profile under which the UID was checked.
    pub fn profile(self) -> PeerProfile {
        self.profile
    }
}

/// Check an accepted or connected stream before reading requests or writing application bytes.
///
/// Uses only kernel credentials and consumes no socket bytes. A credential error or UID mismatch
/// refuses access. The caller must drop the stream on refusal and must retain its connection/task
/// limits; this function neither spawns a task nor sends an error response to an unauthorized peer.
pub fn authorize(
    stream: &UnixStream,
    expected: ExpectedPeer,
) -> Result<AuthenticatedPeer, AuthError> {
    let actual = stream.peer_cred().map_err(|source| AuthError::PeerCredentials { source })?.uid();
    if actual != expected.uid() {
        return Err(AuthError::PeerUidMismatch { expected: expected.uid(), actual });
    }
    Ok(AuthenticatedPeer { uid: actual, profile: expected.profile() })
}

/// Connect and verify the server's kernel UID without sending or reading application bytes.
///
/// The absolute deadline bounds connection establishment. Cancellation drops the unfinished
/// connection future; a mismatch drops the connected stream. An expired deadline refuses without
/// attempting to connect. Callers must provide a trusted endpoint path and independently bound
/// subsequent requests, responses and cleanup; authenticating a peer does not validate that path.
pub async fn connect_checked(
    path: &Path,
    expected: ExpectedPeer,
    deadline: Instant,
) -> Result<UnixStream, AuthError> {
    if deadline <= Instant::now() {
        return Err(AuthError::DeadlineElapsed);
    }
    let stream = tokio::time::timeout_at(deadline, UnixStream::connect(path))
        .await
        .map_err(|_| AuthError::DeadlineElapsed)?
        .map_err(|source| AuthError::Connect { source })?;
    authorize(&stream, expected)?;
    if deadline <= Instant::now() {
        return Err(AuthError::DeadlineElapsed);
    }
    Ok(stream)
}
