//! The control channel's server side (`docs/RUST_GUEST.md` §2): one Unix socket the runner connects
//! to once, the peer checked by kernel credentials and its `/proc` status before the first frame is
//! read, strict bounded frames, one request in flight. The dispatch is portable; the socket and
//! credential parts need Linux.

use crate::{
    episode::{Refused, Service},
    frame::{self, Reply, Request},
    settings::{CONTROL_DIR, CONTROL_SOCK, RUNNER_GID, RUNNER_UID},
    sys,
};
use std::{
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    sync::Arc,
    time::Duration,
};

/// How long the runner has to connect after it started.
pub const CONNECT_LIMIT: Duration = Duration::from_secs(10);

/// Why the channel ended: the run's `done.why` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The runner closed the channel cleanly (it printed its own done line and exited).
    Closed,
    /// A frame or reply did not complete within [`frame::IO_TIMEOUT`].
    Blocked(String),
    /// A bad frame, a bad peer, a second connection.
    Refused(String),
    /// The run became unsafe to continue (`Service::fatal`).
    Fatal(String),
}

impl End {
    pub fn why(&self) -> String {
        match self {
            End::Closed => "runner closed control".into(),
            End::Blocked(w) => format!("control blocked: {w}"),
            End::Refused(w) => format!("control refused: {w}"),
            End::Fatal(w) => w.clone(),
        }
    }
}

/// Bind `/run/control/control.sock`: the directory root:runner 0710, the socket root:runner 0660.
pub fn bind() -> io::Result<UnixListener> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o710).create(CONTROL_DIR)?;
    std::os::unix::fs::chown(CONTROL_DIR, Some(0), Some(RUNNER_GID))?;
    std::fs::set_permissions(CONTROL_DIR, std::fs::Permissions::from_mode(0o710))?;
    let _ = std::fs::remove_file(CONTROL_SOCK);
    let l = UnixListener::bind(CONTROL_SOCK)?;
    std::os::unix::fs::chown(CONTROL_SOCK, Some(0), Some(RUNNER_GID))?;
    std::fs::set_permissions(CONTROL_SOCK, std::fs::Permissions::from_mode(0o660))?;
    Ok(l)
}

/// The runner's `/proc/<pid>/status` at the handshake: `NoNewPrivs`, empty capability sets, its
/// self-applied filter.
pub fn check_runner_status(status: &str) -> Result<(), String> {
    crate::episode::check_status(status, RUNNER_UID)
}

/// Accept the one connection and check the peer (`SO_PEERCRED` uid/gid/pid, then its status) before
/// any byte is read. A wrong peer is closed unread and ends the run.
pub fn accept_runner(
    l: &UnixListener,
    runner_pid: i32,
    expected_filters: u32,
) -> Result<UnixStream, End> {
    use std::os::fd::AsRawFd;
    l.set_nonblocking(true).map_err(|e| End::Refused(format!("listener: {e}")))?;
    let deadline = std::time::Instant::now() + CONNECT_LIMIT;
    let conn = loop {
        match l.accept() {
            Ok((c, _)) => break c,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err(End::Refused(format!(
                        "the runner did not connect within {CONNECT_LIMIT:?}"
                    )));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(End::Refused(format!("accept: {e}"))),
        }
    };
    let (uid, gid, pid) =
        sys::peercred(conn.as_raw_fd()).map_err(|e| End::Refused(format!("peercred: {e}")))?;
    if (uid, gid, pid) != (RUNNER_UID, RUNNER_GID, runner_pid) {
        return Err(End::Refused(format!("peer uid {uid} gid {gid} pid {pid} is not the runner ({RUNNER_UID}:{RUNNER_GID} pid {runner_pid})")));
    }
    let status =
        sys::proc_status(pid).map_err(|e| End::Refused(format!("/proc/{pid}/status: {e}")))?;
    let checked = if expected_filters == 1 {
        check_runner_status(&status)
    } else {
        crate::episode::check_status_with_filters(&status, RUNNER_UID, expected_filters)
    };
    checked.map_err(|e| End::Refused(format!("runner handshake: {e}")))?;
    conn.set_read_timeout(Some(frame::IO_TIMEOUT)).map_err(|e| End::Refused(e.to_string()))?;
    conn.set_write_timeout(Some(frame::IO_TIMEOUT)).map_err(|e| End::Refused(e.to_string()))?;
    Ok(conn)
}

/// Close any further connection unread; a second connection is a `log` fact and ends the run.
pub fn refuse_extra(l: UnixListener, svc: Arc<Service>) {
    let _ = std::thread::Builder::new().name("control-extra".into()).spawn(move || {
        let _ = l.set_nonblocking(false);
        if let Ok((c, _)) = l.accept() {
            drop(c);
            let _ = svc.facts.push(openswarm_proto::Fact::Log {
                line: "control: a second connection was closed unread".into(),
            });
            let mut f = svc.fatal.lock().unwrap_or_else(|e| e.into_inner());
            if f.is_none() {
                *f = Some("control refused: a second connection".into());
            }
        }
    });
}

/// One request: what the service says.
pub fn dispatch(svc: &Arc<Service>, req: Request) -> Reply {
    let refused = |r: Refused| Reply::Refused { why: r.0 };
    match req {
        Request::StartEpisode { launch, episode, prompt, .. } => {
            match svc.start(&launch, episode, &prompt) {
                Ok(()) => Reply::Started { episode },
                Err(r) => refused(r),
            }
        }
        Request::Status { episode } => svc.status(episode).unwrap_or_else(refused),
        Request::Cancel { episode } => match svc.cancel(episode) {
            Ok(()) => Reply::Cancelled { episode },
            Err(r) => refused(r),
        },
        Request::EpisodeResult { episode, why, moves } => match svc.result(episode, &why, moves) {
            Ok(()) => Reply::Recorded { episode },
            Err(r) => refused(r),
        },
    }
}

/// Serve the accepted connection until it ends. A malformed frame is a refusal that ends the run
/// (the runner is pinned code; a bad frame means something else is on the socket).
pub fn serve(mut conn: UnixStream, svc: Arc<Service>) -> End {
    loop {
        if let Some(f) = svc.fatal() {
            return End::Fatal(f);
        }
        let body = match frame::read_frame(&mut conn, frame::MAX_REQUEST) {
            Ok(Some(b)) => b,
            Ok(None) => return End::Closed,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                // no request is fine (the runner may be parked on the edge); only a partial frame
                // is a block
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return End::Blocked("partial frame".into())
            }
            Err(e) => return End::Refused(format!("frame: {e}")),
        };
        let req = match frame::parse_request(&body) {
            Ok(r) => r,
            Err(e) => return End::Refused(format!("request: {e}")),
        };
        let reply = dispatch(&svc, req);
        let bytes = serde_json::to_vec(&reply).expect("a Reply always serialises");
        if let Err(e) = frame::write_frame(&mut conn, &bytes, frame::MAX_REPLY) {
            return if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
                End::Blocked("reply not drained".into())
            } else {
                End::Refused(format!("reply: {e}"))
            };
        }
    }
}

/// A connection-less read/write pair, for tests of the loop off Linux.
#[allow(dead_code)]
pub fn serve_io(r: &mut impl Read, w: &mut impl Write, svc: Arc<Service>) -> End {
    loop {
        if let Some(f) = svc.fatal() {
            return End::Fatal(f);
        }
        let body = match frame::read_frame(r, frame::MAX_REQUEST) {
            Ok(Some(b)) => b,
            Ok(None) => return End::Closed,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return End::Blocked("partial frame".into())
            }
            Err(e) => return End::Refused(format!("frame: {e}")),
        };
        let req = match frame::parse_request(&body) {
            Ok(r) => r,
            Err(e) => return End::Refused(format!("request: {e}")),
        };
        let reply = dispatch(&svc, req);
        let bytes = serde_json::to_vec(&reply).expect("a Reply always serialises");
        if let Err(e) = frame::write_frame(w, &bytes, frame::MAX_REPLY) {
            return End::Refused(format!("reply: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        facts::{Budget, Facts},
        manifest::Manifest,
        settings::Settings,
    };
    use std::{collections::BTreeMap, path::PathBuf};

    fn service() -> Arc<Service> {
        let pairs = [
            ("OPENSWARM_AGENT", "a"),
            ("OPENSWARM_MEM_MIB", "512"),
            ("OPENSWARM_CPU_QUOTA", "50000 100000"),
            ("OPENSWARM_PIDS", "256"),
            ("OPENSWARM_WORK_MIB", "128"),
            ("OPENSWARM_TMP_MIB", "64"),
        ];
        let env =
            crate::settings::from_env(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())))
                .unwrap();
        let s = Settings::resolve(BTreeMap::new(), env).unwrap();
        let m = Manifest::parse(
            format!(r#"{{"v":1,"arch":"{}","rows":{{"swarm":{{"path":"/usr/local/bin/swarm","sha256":"{}"}}}}}}"#, crate::manifest::ARCH, "a".repeat(64)).as_bytes(),
        )
        .unwrap();
        Arc::new(Service::new(
            Arc::new(s),
            Arc::new(m),
            Facts::new(Budget::default()),
            PathBuf::from("/nonexistent"),
        ))
    }

    fn frames(reqs: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for r in reqs {
            v.extend(frame::encode(r.as_bytes(), frame::MAX_REQUEST).unwrap());
        }
        v
    }

    fn replies(out: &[u8]) -> Vec<Reply> {
        let mut cur = io::Cursor::new(out.to_vec());
        let mut v = Vec::new();
        while let Some(b) = frame::read_frame(&mut cur, frame::MAX_REPLY).unwrap() {
            v.push(frame::parse_reply(&b).unwrap());
        }
        v
    }

    #[test]
    fn requests_before_ready_are_refused_and_the_loop_ends_cleanly_on_eof() {
        let svc = service();
        let input = frames(&[
            r#"{"k":"start-episode","launch":"scripted","episode":1,"prompt":""}"#,
            r#"{"k":"status","episode":1}"#,
        ]);
        let mut out = Vec::new();
        let end = serve_io(&mut io::Cursor::new(input), &mut out, svc);
        assert_eq!(end, End::Closed);
        assert_eq!(
            replies(&out),
            [
                Reply::Refused { why: "not ready: the probes have not passed".into() },
                Reply::Refused { why: "episode 1 is not the current one".into() }
            ]
        );
    }

    #[test]
    fn a_bad_frame_ends_the_run_with_a_named_reason() {
        let svc = service();
        let mut out = Vec::new();
        let end = serve_io(
            &mut io::Cursor::new(frames(&[r#"{"k":"status","episode":1,"argv":["/bin/sh"]}"#])),
            &mut out,
            svc.clone(),
        );
        assert_eq!(end, End::Refused("request: unknown field \"argv\"".into()));
        let partial = vec![0, 0, 0, 9, b'{'];
        assert_eq!(
            serve_io(&mut io::Cursor::new(partial), &mut out, svc.clone()),
            End::Blocked("partial frame".into())
        );
        let huge = vec![0, 0x10, 0, 1];
        assert!(matches!(
            serve_io(&mut io::Cursor::new(huge), &mut out, svc.clone()),
            End::Refused(_)
        ));
        let mut f = svc.fatal.lock().unwrap();
        *f = Some("episode 1: proof failed".into());
        drop(f);
        assert_eq!(
            serve_io(
                &mut io::Cursor::new(frames(&[r#"{"k":"status","episode":1}"#])),
                &mut out,
                svc
            ),
            End::Fatal("episode 1: proof failed".into())
        );
    }

    #[test]
    fn ends_name_their_reason() {
        assert_eq!(End::Closed.why(), "runner closed control");
        assert_eq!(End::Blocked("partial frame".into()).why(), "control blocked: partial frame");
        assert!(check_runner_status("Uid:\t1001\t1001\t1001\t1001\n").is_err());
    }
}
