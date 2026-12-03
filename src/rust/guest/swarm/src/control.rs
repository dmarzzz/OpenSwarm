//! The control channel's client side (`docs/RUST_GUEST.md` §2): the runner (uid runner) connects
//! once to the socket init bound, and drives episodes with strict bounded frames. The frame format
//! is shared with init through `#[path]`. One request in flight; a reply that does not come within
//! the timeout ends the run.

use crate::frame::{self, Reply, Request};
use std::{io, os::unix::net::UnixStream, time::Duration};

/// Where init serves the control channel (set by init in the runner's environment).
pub fn socket_path() -> String {
    std::env::var("OPENSWARM_CONTROL").unwrap_or_else(|_| "/run/control/control.sock".into())
}

/// How long a `start-episode` reply may take: init answers only after the child's ready gate (5 s)
/// and its exec (5 s), so the usual [`frame::IO_TIMEOUT`] would cut off a slow but accepted start.
/// Those two are init's own bounds and end in a refusal with a reason; this one ends the runner
/// with none, so it sits well past them. On a contended host the rest of the start (the leaf, the
/// fork, the gates' reads) stretches with the CPU queue: at 200 guests on 40 vCPUs every first
/// start took ~11–13 s and a 12 s bound ended 193 of 200 agents (#12).
pub const START_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Control {
    conn: UnixStream,
}

impl Control {
    /// Connect to init's control socket and set the channel's timeouts.
    pub fn connect() -> io::Result<Control> {
        let conn = UnixStream::connect(socket_path())?;
        conn.set_read_timeout(Some(frame::IO_TIMEOUT))?;
        conn.set_write_timeout(Some(frame::IO_TIMEOUT))?;
        Ok(Control { conn })
    }

    /// A connected stream, with the channel's timeouts (tests: a socket pair stands in for init).
    #[cfg(test)]
    pub fn from_stream(conn: UnixStream) -> io::Result<Control> {
        conn.set_read_timeout(Some(frame::IO_TIMEOUT))?;
        conn.set_write_timeout(Some(frame::IO_TIMEOUT))?;
        Ok(Control { conn })
    }

    /// One request, one reply (strict, bounded): [`START_TIMEOUT`] for `start-episode`,
    /// [`frame::IO_TIMEOUT`] for the rest.
    pub fn call(&mut self, req: &Request) -> Result<Reply, String> {
        let wait = match req {
            Request::StartEpisode { .. } => START_TIMEOUT,
            _ => frame::IO_TIMEOUT,
        };
        self.conn.set_read_timeout(Some(wait)).map_err(|e| format!("control: {e}"))?;
        let bytes = serde_json::to_vec(req).expect("a Request always serialises");
        frame::write_frame(&mut self.conn, &bytes, frame::MAX_REQUEST)
            .map_err(|e| format!("control write: {e}"))?;
        match frame::read_frame(&mut self.conn, frame::MAX_REPLY) {
            Ok(Some(b)) => frame::parse_reply(&b).map_err(|e| format!("control reply: {e}")),
            Ok(None) => Err("control: init closed the channel".into()),
            Err(e) => Err(format!("control read: {e}")),
        }
    }

    /// Poll `status` for `episode` until it is no longer running or `limit` passes.
    pub fn await_episode(&mut self, episode: u32, limit: Duration) -> Result<Reply, String> {
        let end = std::time::Instant::now() + limit;
        loop {
            let reply = self.call(&Request::Status { episode })?;
            match &reply {
                Reply::State { state, .. } if *state != openswarm_proto::EpisodeState::Running => {
                    return Ok(reply)
                }
                Reply::State { .. } => {}
                other => return Err(format!("status: unexpected {other:?}")),
            }
            if std::time::Instant::now() >= end {
                return Err(format!("episode {episode}: no end within {limit:?}"));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}
