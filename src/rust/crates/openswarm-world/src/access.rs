//! Who may connect to the world's three endpoints, decided before any byte is read
//! (`docs/RUST_SERVICE_COMPOSITION.md`, "Identity and socket matrix"), and who owns the tasks
//! that serve them.
//!
//! Every Unix listener here is a [`GuardedListener`]: an accepted stream's kernel peer UID is
//! checked against one [`ExpectedPeer`] and a mismatch drops the stream without reading a request
//! or writing a response. Socket mode bits narrow who can connect; they never replace this check.
//! A listener holds an exclusive instance lock beside its socket, refuses to replace a live
//! listener, and on drop unlinks only the socket inode it created.
//!
//! Two profiles build the listeners. [`DevelopmentAccess`] is the same-UID process profile: every
//! expected peer is [`ExpectedPeer::development_current`], the sockets are the caller's paths at
//! mode `0600`, and the observer may be loopback TCP. [`NativeAccess`] is the registered Linux
//! profile: the agent socket expects the edge UID, the control socket the coordinator UID and the
//! observer socket the registered observer (named reader) UID from one complete [`NativeRoleUids`];
//! the sockets are created at mode `0660` inside a separate, precreated endpoint directory that is
//! verified through the full root-owned ancestor walk ([`TrustedDir`]) and bound through its
//! retained descriptor; the process checks at startup that it runs as the registered world UID; and
//! a loopback TCP observer is refused. Neither profile upgrades into the other.
//!
//! [`ServiceTasks`] owns every accept loop and connection task. Its bounded shutdown stops and
//! joins the listeners first (no accept after that), asks each established connection to finish
//! its reply, and aborts whatever is still running at the bound.
//!
//! [`NativeWorld`] is the complete native constructor: the role map, the endpoint directory, a
//! [`PinnedConfig`], the sealed edge secret as bytes (never a path; see
//! [`openswarm_service_auth::sealed`]) and the Witness journal seam. The native profile does not
//! accept the development [`FileInputLog`](crate::FileInputLog): the only journal it takes is a
//! [`WitnessInputLog`], and a run with no registered witness is refused as
//! [`AccessError::WitnessNotRegistered`]. The Witness RPC itself is C7's; this module owns the
//! seam.
//!
//! # Mechanism caveat
//!
//! Linux `SO_PEERCRED` on a connected socket reports the credentials of the process that called
//! `listen()` (server side) or `connect()` (client side) at that time. A listener inherited from
//! systemd socket activation would therefore present root's credentials to clients and would be
//! bound before this module's UID self-check ran, so the native units must not use socket
//! activation: the world binds its own sockets after the checks in [`NativeAccess::bind`]. Clients
//! check the world's UID with [`openswarm_service_auth::connect_checked`] on the same basis.
//! `fstat` on a bound socket descriptor reports the socket filesystem's pseudo-inode, not the
//! path's, so a listener's identity is the device and inode of the path recorded right after bind,
//! inside a directory only this UID may write and under the instance lock.
//!
//! # Native forbidden-UID test plan
//!
//! Portable tests in `tests/access.rs` prove the contract under one test UID: a listener whose
//! expectation is another UID refuses the current one before any byte is read, the request handler
//! never runs, and no response byte leaves. They cannot prove native role separation. The native
//! matrix test in the same file (`native_matrix`, ignored off the Linux root fixture) runs a child
//! world as the registered world UID and, for every socket, connects as each forbidden service UID
//! (every other role, root and an unregistered UID), sends a valid-looking HTTP request first, and
//! asserts: zero response bytes, the handler counter unchanged, the refusal counter up by one per
//! probe, the authorized UID served; plus socket modes `0660` and groups, the endpoint directory's
//! owner and mode, and that a child started as another UID is refused before binding. The
//! campaign's receipts live under `.runs/rust-migration/native/`.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io,
    net::SocketAddr,
    os::{
        fd::AsRawFd as _,
        unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use hyper::{body::Incoming, service::service_fn, Request};
use hyper_util::rt::{TokioIo, TokioTimer};
use openswarm_proto::Input;
use openswarm_service_auth::{
    authorize,
    sealed::{Secret, TrustedDir},
    AuthError, ExpectedPeer, NativeRoleUids, PeerProfile, ServiceRole,
};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, UnixListener, UnixStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::Instant,
};

use crate::{core::Shared, http::Out, log::InputLog, WorldSource};

/// The agent socket's name in a native endpoint directory (the edge connects here).
pub const AGENT_SOCKET: &str = "agent.sock";
/// The control socket's name in a native endpoint directory (the coordinator connects here).
pub const CONTROL_SOCKET: &str = "control.sock";
/// The observer socket's name in a native endpoint directory (the registered reader connects here).
pub const OBSERVER_SOCKET: &str = "observer.sock";
/// The largest pinned world config accepted.
pub const MAX_CONFIG: usize = 1 << 20;
/// Native socket mode: owner and the endpoint group, nobody else.
const NATIVE_SOCKET_MODE: u32 = 0o660;
/// Development socket mode: the owner only.
const DEVELOPMENT_SOCKET_MODE: u32 = 0o600;
/// How long a connection may take to send its request headers (as the HTTP plumbing's).
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// A connection stream any listener may hand to the HTTP server.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// A boxed connection stream.
pub type BoxedStream = Box<dyn Stream>;

/// Typed refusals of the access profiles. Messages carry no secret bytes or request data.
#[derive(Debug, Error)]
pub enum AccessError {
    /// Something already exists at the guest world slot path: it is neither probed nor replaced.
    #[error("the guest world slot {path} already exists: refused, left untouched")]
    SlotExists {
        /// The slot path.
        path: PathBuf,
    },
    /// Native participant and observer endpoints are Unix sockets; loopback TCP is development
    /// only.
    #[error("the native profile refuses a loopback TCP observer at {addr}: the observer is a Unix socket")]
    LoopbackObserverRefused {
        /// The refused address.
        addr: SocketAddr,
    },
    /// A native run has no registered Witness; the world cannot journal without one.
    #[error("no Witness is registered for this run: the native world refuses to start without its journal")]
    WitnessNotRegistered,
    /// The sealed secret, trimmed, is shorter than the protocol's minimum.
    #[error("the edge secret is shorter than {min} bytes")]
    SecretTooShort {
        /// The protocol's minimum.
        min: usize,
    },
    /// The pinned config is not a JSON object within the bound.
    #[error("pinned world config: {reason}")]
    Config {
        /// What was wrong.
        reason: String,
    },
    /// The process is not the registered world UID.
    #[error("this process runs as UID {actual}, not the registered world UID {registered}")]
    WorldUidMismatch {
        /// The role map's world UID.
        registered: u32,
        /// The kernel's answer.
        actual: u32,
    },
    /// Discovering the current UID (a socket pair's peer credentials) failed.
    #[error("cannot discover the current UID: {source}")]
    CurrentUid {
        /// Original OS error.
        #[source]
        source: io::Error,
    },
    /// The endpoint directory is not an absolute path.
    #[error("endpoint directory {path} is not an absolute path")]
    EndpointDirectoryRelative {
        /// The directory.
        path: PathBuf,
    },
    /// The endpoint directory or one of its ancestors failed the sealed walk.
    #[error("endpoint directory: {source}")]
    EndpointDirectory {
        /// The refusal.
        #[source]
        source: openswarm_service_auth::sealed::SealedError,
    },
    /// Another instance holds this listener's lock.
    #[error("{name} socket {path}: another instance holds its lock")]
    ListenerHeld {
        /// Which listener.
        name: &'static str,
        /// The socket path.
        path: PathBuf,
    },
    /// A live listener answers at this path; it is not replaced.
    #[error("{name} socket {path}: a live listener answers there")]
    ListenerLive {
        /// Which listener.
        name: &'static str,
        /// The socket path.
        path: PathBuf,
    },
    /// Binding, locking or setting the mode or group of a socket failed.
    #[error("{name} socket {path}: {source}")]
    Bind {
        /// Which listener.
        name: &'static str,
        /// The socket path (or loopback address).
        path: PathBuf,
        /// Original OS error.
        #[source]
        source: io::Error,
    },
    /// The peer policy refused: a platform or role-map problem.
    #[error(transparent)]
    Auth(#[from] AuthError),
}

/// Where the observer listens.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ObserverEndpoint {
    /// Loopback TCP, no identity: development only. The native profile refuses it.
    Loopback(SocketAddr),
    /// A guarded Unix socket (`observer.sock` in a native endpoint directory).
    Unix,
}

/// Where a socket is created: the path callers see, and the path the syscalls use (the same, or
/// on Linux a `/proc/self/fd/N/<name>` route through a retained directory descriptor).
#[derive(Debug, Clone)]
pub struct BindTarget {
    path: PathBuf,
    via: PathBuf,
    dir: Option<Arc<TrustedDir>>,
}

impl BindTarget {
    /// A plain path (development).
    pub fn path(path: &Path) -> Self {
        Self { path: path.to_path_buf(), via: path.to_path_buf(), dir: None }
    }

    /// `name` inside a verified directory. The directory's identity is re-verified now; on Linux
    /// the syscalls then resolve through the retained descriptor, so a swapped directory cannot
    /// receive the socket. Elsewhere only the re-verification binds them (native assurance is
    /// Linux's).
    pub fn in_dir(dir: &Arc<TrustedDir>, name: &str) -> Result<Self, AccessError> {
        dir.verify_identity().map_err(|source| AccessError::EndpointDirectory { source })?;
        let path = dir.path().join(name);
        let via = if cfg!(target_os = "linux") {
            PathBuf::from(format!("/proc/self/fd/{}/{name}", dir.as_fd().as_raw_fd()))
        } else {
            path.clone()
        };
        Ok(Self { path, via, dir: Some(dir.clone()) })
    }
}

/// A Unix listener that authenticates the kernel peer before any byte is read.
pub struct GuardedListener {
    listener: UnixListener,
    expected: ExpectedPeer,
    name: &'static str,
    target: BindTarget,
    /// The socket inode this listener created (device, inode): unlinked on drop only while the
    /// path still names it.
    identity: (u64, u64),
    /// The exclusive instance lock beside the socket, held for the listener's lifetime.
    _lock: File,
    accepted: AtomicU64,
    refused: AtomicU64,
}

impl GuardedListener {
    /// Bind at `target` and guard with `expected`.
    ///
    /// Takes the exclusive instance lock `<socket>.lock` beside the socket first
    /// ([`AccessError::ListenerHeld`] if another instance holds it). An existing socket at the path
    /// is probed: one that answers a connect is live and is not replaced
    /// ([`AccessError::ListenerLive`]); a stale one (connection refused) is unlinked. Anything else
    /// at the path is an error. The socket gets `mode`, then `group` when given (the process must
    /// be a member of that group); between bind and chmod the socket briefly has the umask's mode,
    /// and a connection in that window still meets the peer check. The lock file is opened
    /// no-follow and never unlinked (an unlinked-and-recreated lock would let two starters hold
    /// it); after locking, the opened file must still be the one at the path. The liveness probe
    /// against a live sibling registers on that sibling as one connection (accepted or refused),
    /// which its counters show. The created socket's device
    /// and inode are recorded so that drop unlinks it only while the path still names it.
    ///
    /// Profiles call this; a test may pass any [`ExpectedPeer`] to simulate a forbidden UID.
    pub fn bind(
        target: BindTarget,
        expected: ExpectedPeer,
        name: &'static str,
        mode: u32,
        group: Option<u32>,
    ) -> Result<Self, AccessError> {
        let path = target.path.clone();
        let bind_err = |source| AccessError::Bind { name, path: path.clone(), source };
        let lock_path = lock_path(&target.via);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(open_flags::O_NOFOLLOW)
            .open(&lock_path)
            .map_err(bind_err)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(AccessError::ListenerHeld { name, path })
            }
            Err(fs::TryLockError::Error(source)) => return Err(bind_err(source)),
        }
        // the lock is only exclusive while the path still names the inode we locked
        let locked = lock.metadata().map_err(bind_err)?;
        let at_path = fs::symlink_metadata(&lock_path).map_err(bind_err)?;
        if (locked.dev(), locked.ino()) != (at_path.dev(), at_path.ino()) {
            return Err(bind_err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the lock file was replaced",
            )));
        }
        if let Ok(meta) = fs::symlink_metadata(&target.via) {
            if !meta.file_type().is_socket() {
                return Err(bind_err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "exists and is not a socket",
                )));
            }
            match std::os::unix::net::UnixStream::connect(&target.via) {
                Ok(probe) => {
                    drop(probe);
                    return Err(AccessError::ListenerLive { name, path });
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(&target.via).map_err(bind_err)?;
                }
                Err(e) => return Err(bind_err(e)),
            }
        }
        let listener = UnixListener::bind(&target.via).map_err(bind_err)?;
        fs::set_permissions(&target.via, fs::Permissions::from_mode(mode)).map_err(bind_err)?;
        if let Some(gid) = group {
            std::os::unix::fs::lchown(&target.via, None, Some(gid)).map_err(bind_err)?;
        }
        let meta = fs::symlink_metadata(&target.via).map_err(bind_err)?;
        Ok(Self {
            listener,
            expected,
            name,
            target,
            identity: (meta.dev(), meta.ino()),
            _lock: lock,
            accepted: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        })
    }

    /// Accept one connection. `Ok(Some)` is an authenticated stream, nothing read from it yet.
    /// `Ok(None)` is a refused peer: the stream was dropped, nothing was read, nothing was written,
    /// and the refusal was counted and logged (UIDs only). `Err` is the accept failure itself.
    pub async fn accept(&self) -> io::Result<Option<UnixStream>> {
        let (stream, _) = self.listener.accept().await?;
        match authorize(&stream, self.expected) {
            Ok(_) => {
                self.accepted.fetch_add(1, Ordering::Relaxed);
                Ok(Some(stream))
            }
            Err(e) => {
                self.refused.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(listener = self.name, error = %e, "refused a connection before reading it");
                drop(stream);
                Ok(None)
            }
        }
    }

    /// The expectation in force.
    pub fn expected(&self) -> ExpectedPeer {
        self.expected
    }

    /// The socket path.
    pub fn path(&self) -> &Path {
        &self.target.path
    }

    /// The listener's name (`agent`, `control`, `observer`).
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Connections that passed the peer check so far.
    pub fn accepted(&self) -> u64 {
        self.accepted.load(Ordering::Relaxed)
    }

    /// Connections dropped at the peer check so far.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
}

impl fmt::Debug for GuardedListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuardedListener")
            .field("name", &self.name)
            .field("path", &self.target.path)
            .field("expected", &self.expected)
            .field("accepted", &self.accepted())
            .field("refused", &self.refused())
            .finish()
    }
}

impl Drop for GuardedListener {
    /// Unlink the socket only if the path still names the inode this listener created, then
    /// release the lock. The lock file itself stays: unlinking it would open a window in which a
    /// successor locks a fresh inode while a late starter still holds the old one.
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.target.via) &&
            (meta.dev(), meta.ino()) == self.identity
        {
            let _ = fs::remove_file(&self.target.via);
        }
        let _ = &self.target.dir;
    }
}

/// The one open flag the lock needs, as the platform defines it; this crate has no `libc`
/// dependency and no `unsafe`.
mod open_flags {
    #[cfg(target_os = "linux")]
    pub const O_NOFOLLOW: i32 = 0o400000;
    #[cfg(target_os = "macos")]
    pub const O_NOFOLLOW: i32 = 0x0100;
}

fn lock_path(via: &Path) -> PathBuf {
    let mut name = via.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".lock");
    via.with_file_name(name)
}

/// Removes the guest world slot socket on drop, only while the path still names the inode
/// [`bind_slot`] created.
#[derive(Debug)]
pub struct SlotGuard {
    target: BindTarget,
    identity: (u64, u64),
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.target.via) &&
            (meta.dev(), meta.ino()) == self.identity
        {
            let _ = fs::remove_file(&self.target.via);
        }
        let _ = &self.target.dir;
    }
}

/// Bind the one-shot guest world slot at `target` exclusively, mode 0600. Anything already at
/// the path refuses ([`AccessError::SlotExists`]): it is never connected to (a probe would be a
/// second connection on a one-shot slot), never unlinked, and left untouched; `bind(2)` itself is
/// the existence check, so there is no window between a check and the bind. The peer check is the
/// accept's (`openswarm_world_guest::GuestSlot::accept`). Call inside a Tokio runtime.
pub fn bind_slot(target: BindTarget) -> Result<(UnixListener, SlotGuard), AccessError> {
    let path = target.path.clone();
    let bind_err = |source| AccessError::Bind { name: "guest-slot", path: path.clone(), source };
    let listener = match UnixListener::bind(&target.via) {
        Ok(l) => l,
        Err(e)
            if e.kind() == io::ErrorKind::AddrInUse || e.kind() == io::ErrorKind::AlreadyExists =>
        {
            return Err(AccessError::SlotExists { path });
        }
        Err(e) => return Err(bind_err(e)),
    };
    let meta = fs::symlink_metadata(&target.via).map_err(bind_err)?;
    let guard = SlotGuard { target, identity: (meta.dev(), meta.ino()) };
    fs::set_permissions(&guard.target.via, fs::Permissions::from_mode(0o600)).map_err(bind_err)?;
    Ok((listener, guard))
}

/// [`bind_slot`] for the native profile: the slot's directory is verified through root-owned
/// ancestors as this process's ([`TrustedDir::native`]) and the socket bound through it.
pub fn bind_native_slot(path: &Path) -> Result<(UnixListener, SlotGuard), AccessError> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Err(AccessError::Bind {
            name: "guest-slot",
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::InvalidInput, "not a directory/name socket path"),
        });
    };
    let dir = Arc::new(
        TrustedDir::native(dir, current_uid()?)
            .map_err(|source| AccessError::EndpointDirectory { source })?,
    );
    bind_slot(BindTarget::in_dir(&dir, name)?)
}

/// The observer's listener: guarded Unix, or development loopback TCP.
#[derive(Debug)]
pub enum ObserverListener {
    /// A guarded Unix socket.
    Unix(GuardedListener),
    /// Loopback TCP, no peer identity (development only).
    Loopback(TcpListener),
}

impl ObserverListener {
    /// Accept one connection, as [`GuardedListener::accept`]; a loopback connection is never
    /// refused.
    pub async fn accept(&self) -> io::Result<Option<BoxedStream>> {
        match self {
            Self::Unix(l) => Ok(l.accept().await?.map(|s| Box::new(s) as BoxedStream)),
            Self::Loopback(l) => {
                let (s, _) = l.accept().await?;
                let _ = s.set_nodelay(true);
                Ok(Some(Box::new(s)))
            }
        }
    }

    /// Where it listens, for the ready line: `127.0.0.1:port` or the socket path.
    pub fn describe(&self) -> String {
        match self {
            Self::Unix(l) => l.path().display().to_string(),
            Self::Loopback(l) => l.local_addr().map_or_else(|_| "?".into(), |a| a.to_string()),
        }
    }
}

/// The three bound listeners of one profile.
#[derive(Debug)]
pub struct Listeners {
    /// The agent API (the edge).
    pub agent: GuardedListener,
    /// The control API (the coordinator).
    pub control: GuardedListener,
    /// The observer API.
    pub observer: ObserverListener,
    /// Which profile bound them; carried into the ready line and evidence.
    pub profile: PeerProfile,
}

/// The same-UID development profile.
#[derive(Debug, Clone)]
pub struct DevelopmentAccess {
    /// The agent socket path.
    pub agent: PathBuf,
    /// The control socket path.
    pub control: PathBuf,
    /// The observer endpoint; `Unix` puts `observer.sock` beside the agent socket.
    pub observer: ObserverEndpoint,
}

impl DevelopmentAccess {
    /// Bind the three listeners, every Unix one guarded by [`ExpectedPeer::development_current`]
    /// (the current UID, development assurance only). Call inside a Tokio runtime.
    pub async fn bind(&self) -> Result<Listeners, AccessError> {
        let me = ExpectedPeer::development_current()?;
        let agent = GuardedListener::bind(
            BindTarget::path(&self.agent),
            me,
            "agent",
            DEVELOPMENT_SOCKET_MODE,
            None,
        )?;
        let control = GuardedListener::bind(
            BindTarget::path(&self.control),
            me,
            "control",
            DEVELOPMENT_SOCKET_MODE,
            None,
        )?;
        let observer = match self.observer {
            ObserverEndpoint::Loopback(addr) => {
                let bind_err = |source| AccessError::Bind {
                    name: "observer",
                    path: addr.to_string().into(),
                    source,
                };
                if !addr.ip().is_loopback() {
                    return Err(bind_err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a loopback address",
                    )));
                }
                ObserverListener::Loopback(TcpListener::bind(addr).await.map_err(bind_err)?)
            }
            ObserverEndpoint::Unix => {
                let path = self.agent.with_file_name(OBSERVER_SOCKET);
                let l = GuardedListener::bind(
                    BindTarget::path(&path),
                    me,
                    "observer",
                    DEVELOPMENT_SOCKET_MODE,
                    None,
                )?;
                ObserverListener::Unix(l)
            }
        };
        Ok(Listeners { agent, control, observer, profile: PeerProfile::DevelopmentUnix })
    }
}

/// The groups the native sockets are given (`0660`): each a narrowly scoped endpoint group that
/// provisioning created for exactly that caller. The world must be a member of each.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct EndpointGroups {
    /// The edge's group, on `agent.sock`.
    pub agent: u32,
    /// The coordinator's group, on `control.sock`.
    pub control: u32,
    /// The observer's group, on `observer.sock`.
    pub observer: u32,
}

/// The registered native profile: fixed peers per socket from one complete role map.
#[derive(Debug, Clone)]
pub struct NativeAccess {
    roles: NativeRoleUids,
    directory: PathBuf,
    groups: EndpointGroups,
    agent_peer: ExpectedPeer,
    control_peer: ExpectedPeer,
    observer_peer: ExpectedPeer,
}

impl NativeAccess {
    /// Fix the peers: edge on the agent socket, coordinator on control, the registered observer on
    /// the observer socket. Refuses a loopback observer first, then a non-Linux platform (through
    /// [`NativeRoleUids::expected`]). `directory` must be absolute: a precreated endpoint directory
    /// under root-owned ancestors, owned by the world UID, mode without group write or any
    /// other-access, that callers may only traverse.
    pub fn new(
        roles: NativeRoleUids,
        directory: PathBuf,
        observer: ObserverEndpoint,
        groups: EndpointGroups,
    ) -> Result<Self, AccessError> {
        if let ObserverEndpoint::Loopback(addr) = observer {
            return Err(AccessError::LoopbackObserverRefused { addr });
        }
        if !directory.is_absolute() {
            return Err(AccessError::EndpointDirectoryRelative { path: directory });
        }
        let agent_peer = roles.expected(ServiceRole::Edge)?;
        let control_peer = roles.expected(ServiceRole::Coordinator)?;
        let observer_peer = roles.expected(ServiceRole::Observer)?;
        Ok(Self { roles, directory, groups, agent_peer, control_peer, observer_peer })
    }

    /// The role map.
    pub fn roles(&self) -> &NativeRoleUids {
        &self.roles
    }

    /// The endpoint directory.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The peer each socket expects: `(agent, control, observer)`.
    pub fn peers(&self) -> (ExpectedPeer, ExpectedPeer, ExpectedPeer) {
        (self.agent_peer, self.control_peer, self.observer_peer)
    }

    /// Check this process is the registered world UID, walk to the endpoint directory through
    /// root-owned ancestors and retain its descriptor ([`TrustedDir::native`]), then bind
    /// `agent.sock`, `control.sock` and `observer.sock` through it at `0660` with their groups.
    /// Call inside a Tokio runtime. Nothing is bound when any check fails.
    pub async fn bind(&self) -> Result<Listeners, AccessError> {
        let actual = current_uid()?;
        let registered = self.roles.uid(ServiceRole::World);
        if actual != registered {
            return Err(AccessError::WorldUidMismatch { registered, actual });
        }
        let dir = Arc::new(
            TrustedDir::native(&self.directory, actual)
                .map_err(|source| AccessError::EndpointDirectory { source })?,
        );
        let agent = GuardedListener::bind(
            BindTarget::in_dir(&dir, AGENT_SOCKET)?,
            self.agent_peer,
            "agent",
            NATIVE_SOCKET_MODE,
            Some(self.groups.agent),
        )?;
        let control = GuardedListener::bind(
            BindTarget::in_dir(&dir, CONTROL_SOCKET)?,
            self.control_peer,
            "control",
            NATIVE_SOCKET_MODE,
            Some(self.groups.control),
        )?;
        let observer = GuardedListener::bind(
            BindTarget::in_dir(&dir, OBSERVER_SOCKET)?,
            self.observer_peer,
            "observer",
            NATIVE_SOCKET_MODE,
            Some(self.groups.observer),
        )?;
        Ok(Listeners {
            agent,
            control,
            observer: ObserverListener::Unix(observer),
            profile: PeerProfile::NativeLinux,
        })
    }
}

/// The current effective UID, from a socket pair's kernel peer credentials (no unsafe code, no
/// filesystem probe). Needs a Tokio runtime with I/O.
fn current_uid() -> Result<u32, AccessError> {
    let (first, _second) =
        UnixStream::pair().map_err(|source| AccessError::CurrentUid { source })?;
    Ok(first.peer_cred().map_err(|source| AccessError::CurrentUid { source })?.uid())
}

/// A world config pinned by the digest of the bytes it was parsed from.
#[derive(Debug, Clone)]
pub struct PinnedConfig {
    config: Map<String, Value>,
    digest: String,
}

impl PinnedConfig {
    /// Parse `bytes` (at most [`MAX_CONFIG`], a JSON object) and record their SHA-256 as hex.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AccessError> {
        if bytes.len() > MAX_CONFIG {
            return Err(AccessError::Config { reason: format!("larger than {MAX_CONFIG} bytes") });
        }
        let config = match serde_json::from_slice(bytes) {
            Ok(Value::Object(m)) => m,
            Ok(_) => return Err(AccessError::Config { reason: "not a JSON object".into() }),
            Err(e) => return Err(AccessError::Config { reason: e.to_string() }),
        };
        Ok(Self { config, digest: hex::encode(Sha256::digest(bytes)) })
    }

    /// The config.
    pub fn config(&self) -> &Map<String, Value> {
        &self.config
    }

    /// The SHA-256 of the pinned bytes, hex.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Take the config.
    pub fn into_config(self) -> Map<String, Value> {
        self.config
    }
}

/// Why the Witness did not acknowledge an input. Any of these is fatal for the world: the input is
/// not applied and no later input is accepted.
#[derive(Debug, Error)]
pub enum WitnessError {
    /// The Witness could not be reached.
    #[error("the Witness is unavailable: {source}")]
    Unavailable {
        /// Original error.
        #[source]
        source: io::Error,
    },
    /// No acknowledgment within the fixed deadline.
    #[error("the Witness did not acknowledge within {deadline:?}")]
    Timeout {
        /// The deadline.
        deadline: Duration,
    },
    /// The acknowledgment names another sequence number.
    #[error("the Witness acknowledged seq {acknowledged}, not seq {expected}")]
    WrongAcknowledgment {
        /// The input's sequence number.
        expected: u64,
        /// What came back.
        acknowledged: u64,
    },
    /// The acknowledgment has the right sequence but names different canonical input bytes.
    #[error("the Witness acknowledged a different input digest at seq {seq}")]
    WrongDigest {
        /// The input sequence number; input content is never included in this error.
        seq: u64,
    },
    /// The Witness reported a storage failure.
    #[error("the Witness could not store the input: {reason}")]
    Storage {
        /// Its reason.
        reason: String,
    },
}

/// The native input journal: the independent Witness's durable, acknowledged append.
///
/// The sequencer calls this synchronously for every input before applying it (the composition
/// contract's per-input RPC with a fixed deadline and exact sequence/digest acknowledgment). An
/// error means the input is not applied and the world enters its fatal state.
///
/// C7 owns the implementation over the Witness input API; this trait is the seam it fills. No type
/// in this crate implements it: the development [`FileInputLog`](crate::FileInputLog) is not a
/// Witness and cannot be passed where one is required.
pub trait WitnessInputLog: Send {
    /// Append `input` and block until the Witness durably acknowledges exactly `input.seq` and this
    /// input's digest, within the implementation's fixed deadline. Return the received
    /// acknowledgment; [`WitnessJournal`] checks its sequence and `sha256:<hex>` digest of
    /// canonical input JSON + LF.
    fn append_acknowledged(&mut self, input: &Input) -> Result<crate::Ack, WitnessError>;
}

/// What registration says about the Witness for this run.
pub enum WitnessRegistration {
    /// None registered: the native world refuses to start.
    NotRegistered,
    /// The registered Witness's journal.
    Registered(Box<dyn WitnessInputLog>),
}

impl fmt::Debug for WitnessRegistration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotRegistered => "WitnessRegistration::NotRegistered",
            Self::Registered(_) => "WitnessRegistration::Registered(..)",
        })
    }
}

/// The sequencer's [`InputLog`] over a [`WitnessInputLog`]: once an append fails, every later
/// append fails too, so a fatal state cannot be followed by a fabricated close.
pub struct WitnessJournal {
    witness: Box<dyn WitnessInputLog>,
    failed: bool,
}

impl WitnessJournal {
    /// Wrap a registered Witness.
    pub fn new(witness: Box<dyn WitnessInputLog>) -> Self {
        Self { witness, failed: false }
    }
}

/// The expected receipt identity for canonical input JSON followed by one LF.
fn expected_input_ack(input: &Input) -> Result<crate::Ack, WitnessError> {
    let value = serde_json::to_value(input)
        .map_err(|error| WitnessError::Storage { reason: format!("encode input: {error}") })?;
    let mut bytes = openswarm_proto::canonical(&value).into_bytes();
    bytes.push(b'\n');
    Ok(crate::Ack {
        seq: input.seq,
        digest: format!("sha256:{}", hex::encode(Sha256::digest(&bytes))),
    })
}

impl InputLog for WitnessJournal {
    fn append(&mut self, input: &Input) -> Result<crate::Ack, crate::DurabilityError> {
        let fail = |source| crate::DurabilityError {
            path: PathBuf::from("Witness"),
            op: "ack",
            source: io::Error::other(source),
        };
        if self.failed {
            return Err(fail(WitnessError::Storage {
                reason: "the Witness journal is closed after an earlier failure".into(),
            }));
        }
        // Any interrupted/refused append poisons this adapter until a new registered run.
        self.failed = true;
        let expected = expected_input_ack(input).map_err(fail)?;
        let ack = self.witness.append_acknowledged(input).map_err(fail)?;
        if ack.seq != expected.seq {
            return Err(fail(WitnessError::WrongAcknowledgment {
                expected: expected.seq,
                acknowledged: ack.seq,
            }));
        }
        if ack.digest != expected.digest {
            return Err(fail(WitnessError::WrongDigest { seq: expected.seq }));
        }
        self.failed = false;
        Ok(ack)
    }
}

/// Everything a native world server needs, validated together.
pub struct NativeWorld {
    /// The access profile.
    pub access: NativeAccess,
    /// The pinned config.
    pub config: PinnedConfig,
    /// The sealed edge secret, trimmed as the protocol requires.
    pub secret: Secret,
    /// The registered Witness's journal.
    pub witness: Box<dyn WitnessInputLog>,
    /// The run directory (config, logs).
    pub out: PathBuf,
    /// Where `events.jsonl`, `stats.jsonl` and `final.json` are written: the run's
    /// `public/world/` (LIVE_API N3), owned by the world role. The world writes them there and
    /// nowhere else: the Witness's journal is the record, and the bytes are those a development
    /// run writes at its root.
    pub public: PathBuf,
    /// The world.
    pub world: WorldSource,
}

impl NativeWorld {
    /// Validate in this order: loopback observer refused, secret long enough, Witness registered,
    /// then the native peers (which refuse a non-Linux platform). `secret` is the bytes a
    /// [`SealedReader`](openswarm_service_auth::sealed::SealedReader) returned, never a path.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        roles: NativeRoleUids,
        directory: PathBuf,
        observer: ObserverEndpoint,
        groups: EndpointGroups,
        config: PinnedConfig,
        secret: Secret,
        witness: WitnessRegistration,
        out: PathBuf,
        public: PathBuf,
        world: WorldSource,
    ) -> Result<Self, AccessError> {
        if let ObserverEndpoint::Loopback(addr) = observer {
            return Err(AccessError::LoopbackObserverRefused { addr });
        }
        let trimmed = secret.expose().trim_ascii();
        if trimmed.len() < openswarm_proto::tag::MIN_SECRET_BYTES {
            return Err(AccessError::SecretTooShort { min: openswarm_proto::tag::MIN_SECRET_BYTES });
        }
        let secret = Secret::new(trimmed.to_vec());
        let witness = match witness {
            WitnessRegistration::NotRegistered => return Err(AccessError::WitnessNotRegistered),
            WitnessRegistration::Registered(w) => w,
        };
        let access = NativeAccess::new(roles, directory, observer, groups)?;
        Ok(Self { access, config, secret, witness, out, public, world })
    }
}

impl fmt::Debug for NativeWorld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeWorld")
            .field("access", &self.access)
            .field("config_digest", &self.config.digest)
            .field("secret", &self.secret)
            .field("out", &self.out)
            .field("world", &self.world)
            .finish_non_exhaustive()
    }
}

/// What a bounded shutdown did.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct ShutdownReport {
    /// Accept loops stopped and joined (no accept after that).
    pub listeners: usize,
    /// Connections that finished within the bound.
    pub finished: usize,
    /// Connections still running at the bound, aborted.
    pub aborted: usize,
}

/// The owner of every accept loop and connection task of one world server.
///
/// Connection tasks live in one [`JoinSet`]; finished ones are reaped as new ones arrive. A stop
/// signal reaches every connection: it then declines new requests and finishes the reply in
/// flight (hyper's graceful shutdown). [`ServiceTasks::shutdown`] is the only way out and it is
/// bounded.
pub struct ServiceTasks {
    stop: watch::Sender<bool>,
    listeners: Vec<JoinHandle<()>>,
    connections: Arc<Mutex<JoinSet<()>>>,
}

impl Default for ServiceTasks {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceTasks {
    /// No tasks yet.
    pub fn new() -> Self {
        Self { stop: watch::channel(false).0, listeners: Vec::new(), connections: Arc::default() }
    }

    /// Serve every authenticated connection of a guarded listener with `handle`: a refused peer is
    /// dropped unread, an accept error is logged and retried after a growing pause.
    pub fn serve_guarded<F, Fut>(
        &mut self,
        listener: Arc<GuardedListener>,
        shared: Arc<Shared>,
        handle: F,
    ) where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = Out> + Send + 'static,
    {
        let name = listener.name();
        self.serve_with(name, shared, handle, move || {
            let l = listener.clone();
            async move { l.accept().await.map(|s| s.map(|s| Box::new(s) as BoxedStream)) }
        });
    }

    /// As [`ServiceTasks::serve_guarded`], for the observer's listener.
    pub fn serve_observer<F, Fut>(
        &mut self,
        listener: Arc<ObserverListener>,
        shared: Arc<Shared>,
        handle: F,
    ) where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = Out> + Send + 'static,
    {
        self.serve_with("observer", shared, handle, move || {
            let l = listener.clone();
            async move { l.accept().await }
        });
    }

    fn serve_with<A, AFut, F, Fut>(
        &mut self,
        name: &'static str,
        shared: Arc<Shared>,
        handle: F,
        accept: A,
    ) where
        A: Fn() -> AFut + Send + Sync + 'static,
        AFut: Future<Output = io::Result<Option<BoxedStream>>> + Send,
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = Out> + Send + 'static,
    {
        let connections = self.connections.clone();
        let stop = self.stop.subscribe();
        self.listeners.push(tokio::spawn(async move {
            let mut pause = Backoff::default();
            loop {
                match accept().await {
                    Ok(Some(s)) => {
                        pause.reset();
                        let conn = connection(shared.clone(), s, handle.clone(), stop.clone());
                        let mut set = connections.lock().unwrap_or_else(|p| p.into_inner());
                        set.spawn(conn);
                        while set.try_join_next().is_some() {}
                    }
                    Ok(None) => pause.reset(),
                    Err(e) => pause.wait(name, e).await,
                }
            }
        }));
    }

    /// Connection tasks still running (finished ones are reaped first).
    pub fn connections(&self) -> usize {
        let mut set = self.connections.lock().unwrap_or_else(|p| p.into_inner());
        while set.try_join_next().is_some() {}
        set.len()
    }

    /// Stop: abort and join every accept loop (nothing is accepted after this returns), signal
    /// every connection to finish its reply, wait at most `bound` for them, then abort the rest and
    /// join them. Every task this owner spawned has ended when this returns.
    pub async fn shutdown(self, bound: Duration) -> ShutdownReport {
        let deadline = Instant::now() + bound;
        let listeners = self.listeners.len();
        for l in self.listeners {
            l.abort();
            let _ = l.await;
        }
        let _ = self.stop.send(true);
        let mut set =
            std::mem::take(&mut *self.connections.lock().unwrap_or_else(|p| p.into_inner()));
        let mut finished = 0;
        while !set.is_empty() {
            match tokio::time::timeout_at(deadline, set.join_next()).await {
                Ok(Some(_)) => finished += 1,
                Ok(None) | Err(_) => break,
            }
        }
        let aborted = set.len();
        set.abort_all();
        while set.join_next().await.is_some() {}
        ShutdownReport { listeners, finished, aborted }
    }
}

/// Serve one connection with `handle`, counting it in `shared.connections` while it is open; on the
/// stop signal, decline further requests and finish the reply in flight. (The HTTP plumbing's
/// `spawn_conn` serves the same way but owns no handle; this one is owned by [`ServiceTasks`].)
fn connection<F, Fut>(
    shared: Arc<Shared>,
    stream: BoxedStream,
    handle: F,
    mut stop: watch::Receiver<bool>,
) -> impl Future<Output = ()> + Send + 'static
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + Clone + 'static,
    Fut: Future<Output = Out> + Send + 'static,
{
    /// Counts the connection while its task lives, including an abort before or during polling.
    struct Counted(Arc<Shared>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.connections.fetch_sub(1, Ordering::Relaxed);
        }
    }
    async move {
        shared.connections.fetch_add(1, Ordering::Relaxed);
        let _counted = Counted(shared);
        let svc = service_fn(move |req| {
            let h = handle.clone();
            async move { Ok::<_, std::convert::Infallible>(h(req).await) }
        });
        let conn = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT)
            .max_buf_size(32 * 1024)
            .serve_connection(TokioIo::new(stream), svc);
        tokio::pin!(conn);
        let stopped = async move {
            loop {
                if stop.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
                if *stop.borrow() {
                    return;
                }
            }
        };
        tokio::pin!(stopped);
        let result = tokio::select! {
            r = &mut conn => r,
            () = &mut stopped => {
                conn.as_mut().graceful_shutdown();
                conn.await
            }
        };
        if let Err(e) = result {
            tracing::debug!(error = %e, "connection ended");
        }
    }
}

/// The pause after a failed accept (out of file descriptors, say): logged, then doubled from 10 ms
/// to 1 s, so a persistent error never spins a listener's loop.
struct Backoff(Duration);

impl Default for Backoff {
    fn default() -> Self {
        Backoff(Duration::from_millis(10))
    }
}

impl Backoff {
    fn reset(&mut self) {
        self.0 = Duration::from_millis(10);
    }

    async fn wait(&mut self, what: &str, e: io::Error) {
        tracing::warn!(
            "{what} listener: accept failed: {e}; retrying in {} ms",
            self.0.as_millis()
        );
        tokio::time::sleep(self.0).await;
        self.0 = (self.0 * 2).min(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roles() -> NativeRoleUids {
        NativeRoleUids::new(ServiceRole::ALL.map(|r| (r, 3000 + r as u32))).unwrap()
    }

    fn groups() -> EndpointGroups {
        EndpointGroups { agent: 4001, control: 4002, observer: 4003 }
    }

    #[test]
    fn pinned_config_is_a_bounded_json_object_with_a_digest() {
        let c = PinnedConfig::from_bytes(br#"{"a":1}"#).unwrap();
        assert_eq!(c.config()["a"], 1);
        assert_eq!(c.digest(), hex::encode(Sha256::digest(br#"{"a":1}"#)));
        assert!(matches!(PinnedConfig::from_bytes(b"[1]"), Err(AccessError::Config { .. })));
        assert!(matches!(PinnedConfig::from_bytes(b"{"), Err(AccessError::Config { .. })));
        assert!(matches!(
            PinnedConfig::from_bytes(&vec![b' '; MAX_CONFIG + 1]),
            Err(AccessError::Config { .. })
        ));
    }

    #[test]
    fn native_access_refuses_a_loopback_observer_before_anything_else() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let e =
            NativeAccess::new(roles(), "/run/w".into(), ObserverEndpoint::Loopback(addr), groups())
                .unwrap_err();
        assert!(matches!(e, AccessError::LoopbackObserverRefused { addr: a } if a == addr), "{e}");
        let e = NativeAccess::new(roles(), "run/w".into(), ObserverEndpoint::Unix, groups())
            .unwrap_err();
        assert!(matches!(e, AccessError::EndpointDirectoryRelative { .. }), "{e}");
    }

    #[test]
    fn native_world_validates_secret_and_witness_before_the_platform() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let config = || PinnedConfig::from_bytes(b"{}").unwrap();
        let make = |observer, secret: &[u8], witness| {
            NativeWorld::new(
                roles(),
                "/run/w".into(),
                observer,
                groups(),
                config(),
                Secret::new(secret.to_vec()),
                witness,
                "/run/out".into(),
                "/run/out".into(),
                WorldSource::Native("echo".into()),
            )
        };
        let e = make(
            ObserverEndpoint::Loopback(addr),
            b"0123456789abcdef",
            WitnessRegistration::NotRegistered,
        )
        .unwrap_err();
        assert!(matches!(e, AccessError::LoopbackObserverRefused { .. }), "{e}");
        let e = make(ObserverEndpoint::Unix, b"  short  ", WitnessRegistration::NotRegistered)
            .unwrap_err();
        assert!(matches!(e, AccessError::SecretTooShort { min: 16 }), "{e}");
        let e = make(
            ObserverEndpoint::Unix,
            b" 0123456789abcdef\n",
            WitnessRegistration::NotRegistered,
        )
        .unwrap_err();
        assert!(matches!(e, AccessError::WitnessNotRegistered), "{e}");
        assert_eq!(
            format!("{:?}", WitnessRegistration::NotRegistered),
            "WitnessRegistration::NotRegistered"
        );
        let r = make(
            ObserverEndpoint::Unix,
            b" 0123456789abcdef\n",
            WitnessRegistration::Registered(Box::new(Never)),
        );
        #[cfg(target_os = "linux")]
        {
            let w = r.unwrap();
            assert_eq!(w.secret.expose(), b"0123456789abcdef");
            assert_eq!(w.access.peers().0.uid(), roles().uid(ServiceRole::Edge));
            assert_eq!(w.access.peers().1.uid(), roles().uid(ServiceRole::Coordinator));
            assert_eq!(w.access.peers().2.uid(), roles().uid(ServiceRole::Observer));
            assert!(!format!("{w:?}").contains("0123456789abcdef"));
        }
        #[cfg(not(target_os = "linux"))]
        assert!(matches!(r.unwrap_err(), AccessError::Auth(AuthError::UnsupportedPlatform { .. })));
    }

    #[test]
    fn witness_journal_stays_failed() {
        struct Flaky(u32);
        impl WitnessInputLog for Flaky {
            fn append_acknowledged(&mut self, input: &Input) -> Result<crate::Ack, WitnessError> {
                self.0 += 1;
                if input.seq == 2 {
                    Err(WitnessError::WrongAcknowledgment { expected: 2, acknowledged: 1 })
                } else {
                    expected_input_ack(input)
                }
            }
        }
        let input = |seq| Input {
            seq,
            t: 0,
            k: "act".into(),
            agent: None,
            body: None,
            why: None,
            req: None,
        };
        let mut j = WitnessJournal::new(Box::new(Flaky(0)));
        j.append(&input(1)).unwrap();
        let e = j.append(&input(2)).unwrap_err();
        assert!(e.to_string().contains("acknowledged seq 1, not seq 2"), "{e}");
        assert!(j.append(&input(3)).is_err());
    }

    #[test]
    fn witness_journal_checks_received_sequence_and_digest_before_accepting() {
        struct Fixed(crate::Ack, Arc<AtomicU64>);
        impl WitnessInputLog for Fixed {
            fn append_acknowledged(&mut self, _: &Input) -> Result<crate::Ack, WitnessError> {
                self.1.fetch_add(1, Ordering::Relaxed);
                Ok(self.0.clone())
            }
        }
        let input =
            Input { seq: 1, t: 0, k: "open".into(), agent: None, body: None, why: None, req: None };
        let expected = expected_input_ack(&input).unwrap();
        for ack in [
            crate::Ack { seq: 2, digest: expected.digest.clone() },
            crate::Ack { seq: 1, digest: format!("sha256:{}", "0".repeat(64)) },
        ] {
            let calls = Arc::new(AtomicU64::new(0));
            let mut journal = WitnessJournal::new(Box::new(Fixed(ack, calls.clone())));
            assert!(journal.append(&input).is_err());
            assert!(journal.append(&input).is_err());
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
        let calls = Arc::new(AtomicU64::new(0));
        let mut journal = WitnessJournal::new(Box::new(Fixed(expected.clone(), calls)));
        assert_eq!(journal.append(&input).unwrap(), expected);
    }

    /// A Witness that is never asked (construction tests only).
    struct Never;

    impl WitnessInputLog for Never {
        fn append_acknowledged(&mut self, _: &Input) -> Result<crate::Ack, WitnessError> {
            unreachable!("construction tests never append")
        }
    }
}
