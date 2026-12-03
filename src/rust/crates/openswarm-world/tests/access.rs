//! Portable access-control contracts under one test UID: a guarded listener refuses a wrong peer
//! before reading a byte, the handler never runs for it, no response byte leaves, the right peer is
//! served, a live listener is never replaced, drop unlinks only the inode it created, shutdown is
//! bounded, and the native profile refuses what it must. These prove the contract, not native role
//! separation.
//!
//! The mandatory native matrix (`native_matrix`) runs real distinct UIDs. It is `#[ignore]` so the
//! portable run skips it; invoked explicitly (`--ignored`) it **fails** with an error naming every
//! missing prerequisite, never "not run and passed". Its fixture, which root provisions on the
//! Linux worker (also in `src/rust/docs/WORLD-SERVER.md`):
//!
//! | Requirement | Form |
//! |---|---|
//! | platform | Linux, run as root (UID 0), util-linux `setpriv` on `PATH` |
//! | `OPENSWARM_NATIVE_ROLE_UIDS` | `coordinator=UID,edge=UID,world=UID,gateway=UID,witness=UID,observer=UID`: all six, any order, distinct, nonzero; no passwd entries needed |
//! | `OPENSWARM_NATIVE_ENDPOINT_GROUPS` | `agent=GID,control=GID,observer=GID`: three distinct groups (suggested names `osw-ep-agent`, `osw-ep-control`, `osw-ep-observer`); no membership needed, `setpriv` grants them to the child world |
//! | `OPENSWARM_NATIVE_RUN_DIR` | optional, default `/run`: root-owned `0755` under root-owned, non-writable ancestors; the test creates and removes `<dir>/openswarm-native-<pid>/` |
//!
//! ```sh
//! sudo -E env OPENSWARM_NATIVE_ROLE_UIDS=... OPENSWARM_NATIVE_ENDPOINT_GROUPS=... \
//!   cargo test -p openswarm-world --test access native_matrix -- --ignored --nocapture
//! ```
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    collections::BTreeSet,
    fs,
    io::{Read as _, Write as _},
    os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use openswarm_service_auth::{ExpectedPeer, NativeRoleUids, PeerProfile, ServiceRole};
use openswarm_world::{
    access::{
        AccessError, BindTarget, DevelopmentAccess, EndpointGroups, GuardedListener, NativeAccess,
        ObserverEndpoint, ObserverListener, ServiceTasks, AGENT_SOCKET, CONTROL_SOCKET,
        OBSERVER_SOCKET,
    },
    core::Shared,
    http::json_out,
    log::Feed,
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpStream, UnixStream},
    time::timeout,
};

const LIMIT: Duration = Duration::from_secs(5);
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A unique short directory (Darwin's `sockaddr_un` is small), removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let dir = PathBuf::from(format!(
            "/tmp/os-world-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn shared(dir: &Path) -> Arc<Shared> {
    Shared::new("test".into(), BTreeSet::new(), Feed::new(&dir.join("events.jsonl")))
}

/// The current UID from a socket pair's peer credentials; works inside a runtime and, for the
/// synchronous tests, on a runtime of its own.
fn own_uid() -> u32 {
    let read = || {
        let (first, _second) = UnixStream::pair().unwrap();
        first.peer_cred().unwrap().uid()
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        read()
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap()
            .block_on(async { read() })
    }
}

/// Serve `listener` with a handler that counts its calls and answers 200 (after `delay`).
fn serve(
    tasks: &mut ServiceTasks,
    listener: Arc<GuardedListener>,
    shared: Arc<Shared>,
    delay: Duration,
) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    tasks.serve_guarded(listener, shared, move |_req| {
        let c = c.clone();
        async move {
            c.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            json_out(200, &json!({"ok": true}))
        }
    });
    calls
}

fn counting_observer(
    tasks: &mut ServiceTasks,
    listener: Arc<ObserverListener>,
    shared: Arc<Shared>,
) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    tasks.serve_observer(listener, shared, move |_req| {
        let c = c.clone();
        async move {
            c.fetch_add(1, Ordering::SeqCst);
            json_out(200, &json!({"ok": true}))
        }
    });
    calls
}

const REQUEST: &[u8] = b"GET /world/rules HTTP/1.1\r\nHost: x\r\n\r\n";

#[tokio::test]
async fn a_forbidden_uid_is_dropped_before_any_byte_is_parsed() {
    let dir = Dir::new();
    let forbidden = ExpectedPeer::development(own_uid() ^ 1).unwrap();
    let target = BindTarget::path(&dir.path().join("a.sock"));
    let l = Arc::new(GuardedListener::bind(target, forbidden, "agent", 0o600, None).unwrap());
    assert_eq!(fs::metadata(l.path()).unwrap().mode() & 0o777, 0o600);
    let mut tasks = ServiceTasks::new();
    let calls = serve(&mut tasks, l.clone(), shared(dir.path()), Duration::ZERO);

    let mut client = UnixStream::connect(l.path()).await.unwrap();
    // garbage first: a server that parsed before checking would answer 400 or close differently
    client.write_all(b"GET /world/rules HTTP/1.1\r\nHost: x\r\n\r\n\x00garbage").await.unwrap();
    let mut buf = Vec::new();
    let n = timeout(LIMIT, client.read_to_end(&mut buf)).await.unwrap().unwrap_or(0);
    assert_eq!(n, 0, "a refused peer got bytes back: {buf:?}");
    assert!(buf.is_empty());
    // the refusal was counted and the handler never ran
    timeout(LIMIT, async {
        while l.refused() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(l.refused(), 1);
    assert_eq!(l.accepted(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let report = tasks.shutdown(LIMIT).await;
    assert_eq!(report.listeners, 1);
    assert_eq!(report.aborted, 0);
}

#[tokio::test]
async fn the_expected_uid_is_served_and_the_observer_stays_read_only_over_a_guarded_socket() {
    let dir = Dir::new();
    let access = DevelopmentAccess {
        agent: dir.path().join("a.sock"),
        control: dir.path().join("c.sock"),
        observer: ObserverEndpoint::Unix,
    };
    let listeners = access.bind().await.unwrap();
    assert_eq!(listeners.profile, PeerProfile::DevelopmentUnix);
    assert_eq!(listeners.agent.expected().uid(), own_uid());
    let ObserverListener::Unix(obs) = &listeners.observer else { panic!("a unix observer") };
    assert_eq!(obs.path(), dir.path().join("observer.sock"));
    let agent = Arc::new(listeners.agent);
    let mut tasks = ServiceTasks::new();
    let calls = serve(&mut tasks, agent.clone(), shared(dir.path()), Duration::ZERO);

    let mut client = UnixStream::connect(agent.path()).await.unwrap();
    client.write_all(REQUEST).await.unwrap();
    let mut buf = [0; 64];
    let n = timeout(LIMIT, client.read(&mut buf)).await.unwrap().unwrap();
    assert!(buf[..n].starts_with(b"HTTP/1.1 200"), "{:?}", String::from_utf8_lossy(&buf[..n]));
    assert_eq!(agent.accepted(), 1);
    assert_eq!(agent.refused(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(client);

    // the observer's guarded socket goes through the same accept path
    let obs = Arc::new(listeners.observer);
    let calls = counting_observer(&mut tasks, obs.clone(), shared(dir.path()));
    let mut client = UnixStream::connect(obs.describe()).await.unwrap();
    client.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    let n = timeout(LIMIT, client.read(&mut buf)).await.unwrap().unwrap();
    assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(client);
    let report = tasks.shutdown(LIMIT).await;
    assert_eq!(report.listeners, 2);
    assert_eq!(report.aborted, 0);
}

#[tokio::test]
async fn the_development_loopback_observer_is_bound_and_described() {
    let dir = Dir::new();
    let access = DevelopmentAccess {
        agent: dir.path().join("a.sock"),
        control: dir.path().join("c.sock"),
        observer: ObserverEndpoint::Loopback("127.0.0.1:0".parse().unwrap()),
    };
    let listeners = access.bind().await.unwrap();
    let addr = listeners.observer.describe();
    assert!(addr.starts_with("127.0.0.1:"), "{addr}");
    let obs = Arc::new(listeners.observer);
    let mut tasks = ServiceTasks::new();
    let calls = counting_observer(&mut tasks, obs, shared(dir.path()));
    let mut client = TcpStream::connect(&addr).await.unwrap();
    client.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    let mut buf = [0; 64];
    let n = timeout(LIMIT, client.read(&mut buf)).await.unwrap().unwrap();
    assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(client);
    tasks.shutdown(LIMIT).await;

    // a non-loopback observer is refused at bind
    let access = DevelopmentAccess {
        agent: dir.path().join("a2.sock"),
        control: dir.path().join("c2.sock"),
        observer: ObserverEndpoint::Loopback("0.0.0.0:0".parse().unwrap()),
    };
    assert!(matches!(access.bind().await.unwrap_err(), AccessError::Bind { name: "observer", .. }));
}

#[tokio::test]
async fn a_live_listener_is_never_replaced_and_a_stale_socket_is() {
    let dir = Dir::new();
    let me = ExpectedPeer::development_current().unwrap();
    let path = dir.path().join("a.sock");
    let a = GuardedListener::bind(BindTarget::path(&path), me, "agent", 0o600, None).unwrap();
    // the instance lock refuses a second listener on the same path while the first lives
    let e = GuardedListener::bind(BindTarget::path(&path), me, "agent", 0o600, None).unwrap_err();
    assert!(
        matches!(&e, AccessError::ListenerHeld { name: "agent", path: p } if p == &path),
        "{e}"
    );
    assert!(path.exists(), "the live socket was unlinked by the refused bind");
    drop(a);
    assert!(!path.exists(), "drop unlinks the socket it created");

    // a foreign live listener (no lock of ours) answers a connect: refused, not replaced
    let foreign = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let e = GuardedListener::bind(BindTarget::path(&path), me, "agent", 0o600, None).unwrap_err();
    assert!(matches!(&e, AccessError::ListenerLive { name: "agent", .. }), "{e}");
    let (_probe, _) = foreign.accept().unwrap();
    assert!(path.exists());
    drop(foreign);
    // the std listener leaves a stale socket behind: connection refused, so it is replaced
    assert!(path.exists());
    let b = GuardedListener::bind(BindTarget::path(&path), me, "agent", 0o600, None).unwrap();
    assert!(UnixStream::connect(&path).await.is_ok());

    // drop unlinks only the inode it created: a replacement at the path survives the old drop
    fs::remove_file(&path).unwrap();
    let replacement = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let ino = fs::symlink_metadata(&path).unwrap().ino();
    drop(b);
    assert_eq!(
        fs::symlink_metadata(&path).unwrap().ino(),
        ino,
        "the old listener unlinked a socket it did not create"
    );
    drop(replacement);
    // the lock file is never unlinked: an unlinked-and-recreated lock would let two starters hold
    // it
    assert!(dir.path().join("a.sock.lock").exists(), "the lock file must outlive the listener");
}

#[tokio::test]
async fn shutdown_is_bounded_and_nothing_is_accepted_after_it() {
    let dir = Dir::new();
    let me = ExpectedPeer::development_current().unwrap();
    let l = Arc::new(
        GuardedListener::bind(
            BindTarget::path(&dir.path().join("a.sock")),
            me,
            "agent",
            0o600,
            None,
        )
        .unwrap(),
    );
    let mut tasks = ServiceTasks::new();
    // a handler that never finishes: its connection must be aborted at the bound
    let calls = serve(&mut tasks, l.clone(), shared(dir.path()), Duration::from_secs(3600));
    let mut stuck = UnixStream::connect(l.path()).await.unwrap();
    stuck.write_all(REQUEST).await.unwrap();
    timeout(LIMIT, async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // an idle keep-alive connection: closed by the graceful shutdown, nothing aborted
    let mut idle = UnixStream::connect(l.path()).await.unwrap();
    timeout(LIMIT, async {
        while tasks.connections() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    let started = std::time::Instant::now();
    let report = tasks.shutdown(Duration::from_millis(300)).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(2), "shutdown took {took:?}");
    assert_eq!(report.listeners, 1);
    assert_eq!(report.aborted, 1, "{report:?}");
    assert_eq!(report.finished, 1, "{report:?}");
    // every task ended: the stuck client and the idle client both see EOF
    let mut buf = [0; 64];
    assert_eq!(timeout(LIMIT, stuck.read(&mut buf)).await.unwrap().unwrap_or(0), 0);
    assert_eq!(timeout(LIMIT, idle.read(&mut buf)).await.unwrap().unwrap_or(0), 0);
    // nothing is accepted after shutdown: a new connection queues in the backlog, is never served,
    // and sees EOF once the listener is dropped
    let mut late = UnixStream::connect(l.path()).await.unwrap();
    late.write_all(REQUEST).await.unwrap();
    assert_eq!(l.accepted(), 2);
    drop(l);
    assert_eq!(timeout(LIMIT, late.read(&mut buf)).await.unwrap().unwrap_or(0), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(UnixStream::connect(dir.path().join("a.sock")).await.is_err());
}

#[tokio::test]
async fn the_native_profile_refuses_a_loopback_observer_and_a_foreign_world_uid() {
    let dir = Dir::new();
    let roles = NativeRoleUids::new(ServiceRole::ALL.map(|r| (r, 3000 + r as u32))).unwrap();
    let groups = EndpointGroups { agent: 1, control: 1, observer: 1 };
    let addr = "127.0.0.1:0".parse().unwrap();
    let e = NativeAccess::new(
        roles.clone(),
        dir.path().to_path_buf(),
        ObserverEndpoint::Loopback(addr),
        groups,
    )
    .unwrap_err();
    assert!(matches!(e, AccessError::LoopbackObserverRefused { addr: a } if a == addr), "{e}");

    match NativeAccess::new(roles.clone(), dir.path().to_path_buf(), ObserverEndpoint::Unix, groups)
    {
        // Linux: the peers are fixed, and binding refuses this process (not UID 3002) before any
        // socket exists
        Ok(native) => {
            let (a, c, o) = native.peers();
            assert_eq!(a.uid(), roles.uid(ServiceRole::Edge));
            assert_eq!(c.uid(), roles.uid(ServiceRole::Coordinator));
            assert_eq!(o.uid(), roles.uid(ServiceRole::Observer));
            assert_eq!(a.profile(), PeerProfile::NativeLinux);
            let e = native.bind().await.unwrap_err();
            assert!(
                matches!(e, AccessError::WorldUidMismatch { registered, actual } if registered == roles.uid(ServiceRole::World) && actual == own_uid()),
                "{e}"
            );
            assert!(!dir.path().join("agent.sock").exists());
        }
        // elsewhere the native peer policy is unsupported: refused at construction, never
        // downgraded
        Err(e) => assert!(
            matches!(
                e,
                AccessError::Auth(openswarm_service_auth::AuthError::UnsupportedPlatform { .. })
            ),
            "{e}"
        ),
    }
}

// ---- the native matrix: real distinct UIDs on the Linux root fixture ----------------------------
//
// `native_matrix` runs as root with the fixture described at the top of this file. It creates the
// endpoint directory under the run directory, re-executes this test binary through util-linux
// `setpriv` as the world UID with the three endpoint groups (`native_child_world`) and as every
// probe UID (`native_child_probe`), and reads their reports from files it named, so the libtest
// harness's own stdout never mixes in. (`CommandExt::groups` is unstable, and std drops the
// supplementary groups when it changes the UID, so the world child could not `chgrp` its sockets
// without `setpriv`.) Run:
//
//   sudo -E cargo test -p openswarm-world --test access native_matrix -- --ignored --nocapture

const CHILD_ENV: &str = "OPENSWARM_NATIVE_CHILD";
const OUT_ENV: &str = "OPENSWARM_NATIVE_CHILD_OUT";
const DIR_ENV: &str = "OPENSWARM_NATIVE_CHILD_DIR";
const SOCKET_ENV: &str = "OPENSWARM_NATIVE_PROBE_SOCKET";
const ROLES_ENV: &str = "OPENSWARM_NATIVE_ROLE_UIDS";
const GROUPS_ENV: &str = "OPENSWARM_NATIVE_ENDPOINT_GROUPS";
const RUN_DIR_ENV: &str = "OPENSWARM_NATIVE_RUN_DIR";

/// The provisioned fixture, parsed from the environment.
#[derive(Debug)]
struct NativeFixture {
    roles: NativeRoleUids,
    groups: EndpointGroups,
    run_dir: PathBuf,
}

/// `name=number,...` with exactly `names`, any order, no repeats.
fn parse_named(var: &str, spec: &str, names: &[&str]) -> Result<Vec<u32>, String> {
    let mut out = vec![None; names.len()];
    for item in spec.split(',') {
        let Some((name, value)) = item.split_once('=') else {
            return Err(format!("{var}: {item:?} is not `name=number`"));
        };
        let Some(i) = names.iter().position(|n| *n == name.trim()) else {
            return Err(format!("{var}: unknown name {name:?} (expected {names:?})"));
        };
        let Ok(n) = value.trim().parse::<u32>() else {
            return Err(format!("{var}: {value:?} is not a number for {name}"));
        };
        if out[i].replace(n).is_some() {
            return Err(format!("{var}: {name} given twice"));
        }
    }
    out.into_iter()
        .zip(names)
        .map(|(v, n)| v.ok_or_else(|| format!("{var}: {n} is missing")))
        .collect()
}

impl NativeFixture {
    /// Parse the two specs (pure, so it is testable everywhere).
    fn parse(roles: &str, groups: &str) -> Result<Self, Vec<String>> {
        let mut missing = Vec::new();
        let roles = parse_named(
            ROLES_ENV,
            roles,
            &["coordinator", "edge", "world", "gateway", "witness", "observer"],
        )
        .and_then(|u| {
            NativeRoleUids::new([
                (ServiceRole::Coordinator, u[0]),
                (ServiceRole::Edge, u[1]),
                (ServiceRole::World, u[2]),
                (ServiceRole::Gateway, u[3]),
                (ServiceRole::Witness, u[4]),
                (ServiceRole::Observer, u[5]),
            ])
            .map_err(|e| format!("{ROLES_ENV}: {e}"))
        })
        .map_err(|e| missing.push(e))
        .ok();
        let groups = parse_named(GROUPS_ENV, groups, &["agent", "control", "observer"])
            .and_then(|g| {
                if g[0] == g[1] || g[1] == g[2] || g[0] == g[2] {
                    return Err(format!("{GROUPS_ENV}: the three groups must be distinct"));
                }
                Ok(EndpointGroups { agent: g[0], control: g[1], observer: g[2] })
            })
            .map_err(|e| missing.push(e))
            .ok();
        match (roles, groups) {
            (Some(roles), Some(groups)) if missing.is_empty() => {
                let run_dir = std::env::var_os(RUN_DIR_ENV)
                    .map_or_else(|| PathBuf::from("/run"), PathBuf::from);
                Ok(Self { roles, groups, run_dir })
            }
            _ => Err(missing),
        }
    }

    /// Every prerequisite of the matrix, each failure named; `Err` lists all of them at once.
    fn from_env() -> Result<Self, Vec<String>> {
        let mut missing = Vec::new();
        if !cfg!(target_os = "linux") {
            missing.push(format!(
                "platform: Linux SO_PEERCRED required, this is {}",
                std::env::consts::OS
            ));
        }
        if own_uid() != 0 {
            missing.push(format!(
                "root: the matrix re-executes as the service UIDs, this is UID {}",
                own_uid()
            ));
        }
        // a PATH lookup, not a spawn: a forked child could inherit a sibling test's listener fd
        let on_path = std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| {
                fs::metadata(dir.join("setpriv"))
                    .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
            })
        });
        if !on_path {
            missing.push("setpriv: util-linux `setpriv` is not on PATH".into());
        }
        let roles = std::env::var(ROLES_ENV).unwrap_or_default();
        let groups = std::env::var(GROUPS_ENV).unwrap_or_default();
        if roles.is_empty() {
            missing.push(format!("{ROLES_ENV} is unset"));
        }
        if groups.is_empty() {
            missing.push(format!("{GROUPS_ENV} is unset"));
        }
        let parsed = if roles.is_empty() || groups.is_empty() {
            Err(Vec::new())
        } else {
            Self::parse(&roles, &groups)
        };
        match parsed {
            Ok(f) if missing.is_empty() => Ok(f),
            Ok(_) => Err(missing),
            Err(more) => {
                missing.extend(more);
                Err(missing)
            }
        }
    }

    /// The fixture, or a test failure naming everything missing.
    fn require() -> Self {
        Self::from_env().unwrap_or_else(|missing| {
            panic!(
                "native prerequisites missing ({}):\n  - {}",
                missing.len(),
                missing.join("\n  - ")
            )
        })
    }
}

#[test]
fn the_native_fixture_parser_names_every_missing_item() {
    let ok = NativeFixture::parse(
        "observer=1006,coordinator=1001,edge=1002,world=1003,gateway=1004,witness=1005",
        "agent=2001,control=2002,observer=2003",
    )
    .unwrap();
    assert_eq!(ok.roles.uid(ServiceRole::World), 1003);
    assert_eq!(ok.groups, EndpointGroups { agent: 2001, control: 2002, observer: 2003 });
    let e = NativeFixture::parse("coordinator=1001,edge=1002", "agent=1,control=1,observer=2")
        .unwrap_err();
    assert_eq!(e.len(), 2, "{e:?}");
    assert!(e[0].contains(ROLES_ENV) && e[0].contains("world is missing"), "{e:?}");
    assert!(e[1].contains(GROUPS_ENV) && e[1].contains("distinct"), "{e:?}");
    let e = NativeFixture::parse(
        "coordinator=1,edge=1,world=3,gateway=4,witness=5,observer=6",
        "agent=x",
    )
    .unwrap_err();
    assert!(e[0].contains("share UID 1"), "{e:?}");
    assert!(e[1].contains("not a number"), "{e:?}");
    // explicitly invoked without the fixture, the matrix fails and names what is missing
    if std::env::var_os(ROLES_ENV).is_none() {
        let e = NativeFixture::from_env().unwrap_err();
        assert!(e.iter().any(|m| m.contains(ROLES_ENV)), "{e:?}");
        assert!(e.iter().any(|m| m.contains(GROUPS_ENV)), "{e:?}");
    }
}

fn write_report(path: &Path, v: &Value) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(v).unwrap()).unwrap();
    fs::rename(tmp, path).unwrap();
}

fn wait_report(path: &Path, limit: Duration) -> Value {
    let until = std::time::Instant::now() + limit;
    while std::time::Instant::now() < until {
        if let Ok(bytes) = fs::read(path) {
            return serde_json::from_slice(&bytes).unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("no report at {} within {limit:?}", path.display());
}

/// Child mode: bind the native listeners as the world UID, serve a counting handler, report the
/// socket paths, wait for stdin to close, shut down and report the counters.
#[test]
#[ignore = "native child: invoked by native_matrix only"]
fn native_child_world() {
    assert_eq!(
        std::env::var(CHILD_ENV).as_deref(),
        Ok("world"),
        "native prerequisite missing: {CHILD_ENV} must be `world`"
    );
    let out = PathBuf::from(std::env::var(OUT_ENV).expect(OUT_ENV));
    let dir = PathBuf::from(std::env::var(DIR_ENV).expect(DIR_ENV));
    // The root-only orchestration prerequisites were checked by the parent. This child is
    // deliberately re-executed as a nonroot service UID; retain the strict fixture parsing here.
    let fixture = NativeFixture::parse(
        &std::env::var(ROLES_ENV).expect(ROLES_ENV),
        &std::env::var(GROUPS_ENV).expect(GROUPS_ENV),
    )
    .expect("native child role/group configuration");
    let access =
        NativeAccess::new(fixture.roles, dir.clone(), ObserverEndpoint::Unix, fixture.groups)
            .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async move {
        let listeners = match access.bind().await {
            Ok(l) => l,
            Err(e) => {
                write_report(&out, &json!({"error": e.to_string()}));
                panic!("bind refused: {e}");
            }
        };
        assert_eq!(listeners.profile, PeerProfile::NativeLinux);
        let agent = Arc::new(listeners.agent);
        let control = Arc::new(listeners.control);
        let observer = Arc::new(listeners.observer);
        let mut tasks = ServiceTasks::new();
        let sh = shared(&dir);
        let agent_calls = serve(&mut tasks, agent.clone(), sh.clone(), Duration::ZERO);
        let control_calls = serve(&mut tasks, control.clone(), sh.clone(), Duration::ZERO);
        let observer_calls = counting_observer(&mut tasks, observer.clone(), sh);
        write_report(&out, &json!({"ready": true}));
        // run until the parent closes our stdin
        tokio::task::spawn_blocking(|| {
            let mut sink = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut sink);
        })
        .await
        .unwrap();
        let report = tasks.shutdown(LIMIT).await;
        let ObserverListener::Unix(obs) = &*observer else { unreachable!("native observers are unix sockets") };
        write_report(
            &out.with_extension("done"),
            &json!({
                "agent": {"accepted": agent.accepted(), "refused": agent.refused(), "calls": agent_calls.load(Ordering::SeqCst)},
                "control": {"accepted": control.accepted(), "refused": control.refused(), "calls": control_calls.load(Ordering::SeqCst)},
                "observer": {"accepted": obs.accepted(), "refused": obs.refused(), "calls": observer_calls.load(Ordering::SeqCst)},
                "shutdown": {"listeners": report.listeners, "finished": report.finished, "aborted": report.aborted},
            }),
        );
    });
}

/// Child mode: connect to one socket as whatever UID the parent gave this process, send a request
/// first, read to EOF (bounded), and report how many bytes came back.
#[test]
#[ignore = "native child: invoked by native_matrix only"]
fn native_child_probe() {
    assert_eq!(
        std::env::var(CHILD_ENV).as_deref(),
        Ok("probe"),
        "native prerequisite missing: {CHILD_ENV} must be `probe`"
    );
    let out = PathBuf::from(std::env::var(OUT_ENV).expect(OUT_ENV));
    let socket = PathBuf::from(std::env::var(SOCKET_ENV).expect(SOCKET_ENV));
    let report = match std::os::unix::net::UnixStream::connect(&socket) {
        Err(e) => json!({"connect": e.to_string(), "bytes": 0}),
        Ok(mut s) => {
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
            let mut bytes = Vec::new();
            let _ = s.read_to_end(&mut bytes);
            json!({"bytes": bytes.len(), "head": String::from_utf8_lossy(&bytes[..bytes.len().min(16)])})
        }
    };
    write_report(&out, &report);
}

fn child(
    mode: &str,
    uid: u32,
    gid: u32,
    groups: &[u32],
    envs: &[(&str, String)],
) -> std::process::Child {
    let exe = std::env::current_exe().unwrap();
    let groups: Vec<String> = groups.iter().map(u32::to_string).collect();
    let mut cmd = Command::new("setpriv");
    cmd.arg(format!("--reuid={uid}"))
        .arg(format!("--regid={gid}"))
        .arg(format!("--groups={}", groups.join(",")))
        .arg("--")
        .arg(exe)
        .args([
            "--exact",
            &format!("native_child_{mode}"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.spawn().unwrap_or_else(|e| {
        panic!("native prerequisite missing: cannot spawn util-linux setpriv: {e}")
    })
}

fn probe(socket: &Path, uid: u32, gid: u32, groups: &[u32], out: &Path) -> Value {
    let _ = fs::remove_file(out);
    let mut c = child(
        "probe",
        uid,
        gid,
        groups,
        &[(OUT_ENV, out.display().to_string()), (SOCKET_ENV, socket.display().to_string())],
    );
    let status = c.wait().unwrap();
    assert!(status.success(), "probe as UID {uid} failed: {status}");
    wait_report(out, LIMIT)
}

/// The mandatory native matrix. Skipped by the portable run (`#[ignore]`); when invoked it either
/// runs the whole matrix on the fixture or fails naming every missing prerequisite.
#[test]
#[ignore = "native: needs the Linux root fixture (OPENSWARM_NATIVE_ROLE_UIDS, OPENSWARM_NATIVE_ENDPOINT_GROUPS, setpriv); fails, never passes, without it"]
fn native_matrix() {
    let NativeFixture { roles, groups, run_dir } = NativeFixture::require();
    let all_groups = [groups.agent, groups.control, groups.observer];
    let world = roles.uid(ServiceRole::World);
    let base = run_dir.join(format!("openswarm-native-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o755).create(&base).unwrap();
    let dir = base.join("endpoints");
    fs::DirBuilder::new().mode(0o750).create(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
    std::os::unix::fs::lchown(&dir, Some(world), Some(groups.agent)).unwrap();
    let reports = base.join("reports");
    fs::DirBuilder::new().mode(0o777).create(&reports).unwrap();
    fs::set_permissions(&reports, fs::Permissions::from_mode(0o777)).unwrap();
    let result =
        std::panic::catch_unwind(|| run_native_matrix(&roles, groups, &all_groups, &dir, &reports));
    let _ = fs::remove_dir_all(&base);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

fn run_native_matrix(
    roles: &NativeRoleUids,
    groups: EndpointGroups,
    all_groups: &[u32],
    dir: &Path,
    reports: &Path,
) {
    let world = roles.uid(ServiceRole::World);
    let envs = |out: &Path| {
        vec![
            (OUT_ENV, out.display().to_string()),
            (DIR_ENV, dir.display().to_string()),
            (ROLES_ENV, std::env::var(ROLES_ENV).unwrap()),
            (GROUPS_ENV, std::env::var(GROUPS_ENV).unwrap()),
        ]
    };

    // 1. a child started as the coordinator UID is refused before binding
    let out = reports.join("wrong-uid.json");
    let mut wrong =
        child("world", roles.uid(ServiceRole::Coordinator), groups.agent, all_groups, &envs(&out));
    assert!(!wrong.wait().unwrap().success());
    let report = wait_report(&out, LIMIT);
    assert!(report["error"].as_str().unwrap().contains("not the registered world UID"), "{report}");
    assert!(!dir.join(AGENT_SOCKET).exists());

    // 2. the world child binds as the registered world UID
    let out = reports.join("world.json");
    let mut world_child = child("world", world, groups.agent, all_groups, &envs(&out));
    let ready = wait_report(&out, LIMIT);
    assert_eq!(ready["ready"], true, "{ready}");
    let sockets = [
        (AGENT_SOCKET, groups.agent, ServiceRole::Edge),
        (CONTROL_SOCKET, groups.control, ServiceRole::Coordinator),
        (OBSERVER_SOCKET, groups.observer, ServiceRole::Observer),
    ];
    // socket modes, groups and the directory
    let meta = fs::symlink_metadata(dir).unwrap();
    assert_eq!(meta.uid(), world);
    assert_eq!(meta.mode() & 0o777, 0o750);
    for (name, gid, _) in sockets {
        let meta = fs::symlink_metadata(dir.join(name)).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.mode() & 0o777, 0o660, "{name}");
        assert_eq!(meta.gid(), gid, "{name}");
        assert_eq!(meta.uid(), world, "{name}");
    }

    // 3. every forbidden UID on every socket: zero bytes back; the authorized UID is served
    let unregistered = ServiceRole::ALL.iter().map(|r| roles.uid(*r)).max().unwrap() + 1;
    let mut expected_refused = [0u64; 3];
    for (i, (name, _, authorized)) in sockets.iter().enumerate() {
        let socket = dir.join(name);
        let mut forbidden: Vec<u32> =
            ServiceRole::ALL.iter().filter(|r| *r != authorized).map(|r| roles.uid(*r)).collect();
        forbidden.push(0);
        forbidden.push(unregistered);
        for uid in forbidden {
            let out = reports.join(format!("probe-{name}-{uid}.json"));
            let r = probe(&socket, uid, groups.agent, all_groups, &out);
            assert_eq!(r["bytes"], 0, "UID {uid} on {name} got bytes: {r}");
            assert!(r.get("connect").is_none(), "UID {uid} on {name} could not connect: {r} (the peer check, not the mode, must refuse)");
            expected_refused[i] += 1;
        }
        let out = reports.join(format!("probe-{name}-authorized.json"));
        let r = probe(&socket, roles.uid(*authorized), groups.agent, all_groups, &out);
        assert!(r["bytes"].as_u64().unwrap() > 0, "{r}");
        assert!(r["head"].as_str().unwrap().starts_with("HTTP/1.1 200"), "{r}");
    }

    // 4. the counters: one refusal per forbidden probe, one acceptance and one handler call per
    //    socket
    drop(world_child.stdin.take());
    assert!(world_child.wait().unwrap().success());
    let done = wait_report(&reports.join("world.done"), LIMIT);
    for (i, (name, _, _)) in sockets.iter().enumerate() {
        let key = name.trim_end_matches(".sock");
        assert_eq!(done[key]["refused"], expected_refused[i], "{name}: {done}");
        assert_eq!(done[key]["accepted"], 1, "{name}: {done}");
        assert_eq!(done[key]["calls"], 1, "{name}: {done}");
    }
    assert_eq!(done["shutdown"]["listeners"], 3, "{done}");
    assert_eq!(done["shutdown"]["aborted"], 0, "{done}");
    for (name, _, _) in sockets {
        assert!(!dir.join(name).exists(), "{name} not unlinked at shutdown");
    }
}
