//! The edge as `swarm` sees it: JSON in, JSON out, and the difference between an answer and
//! silence.

use crate::{
    cli::{self, Cmd},
    http,
};
use serde_json::{json, Value};
use std::{net::SocketAddr, path::PathBuf, time::Duration};

/// What the tool reads from the edge at most.
const MAX_BODY: usize = 1024 * 1024;

/// One reply from the edge.
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// 2xx with a JSON body that is not `{ok: false}`.
    Ok(Value),
    /// The world answered and said no: a non-2xx status or `{ok: false}`. The body (or a
    /// synthesised error).
    Refused(u16, Value),
    /// No answer from the world: no connection, the forwarder's 502, or a body that is not JSON.
    Silent(String),
}

pub struct Edge {
    pub addr: SocketAddr,
    pub cursor_file: PathBuf,
}

/// `http://<ip>:<port>` only; anything else is refused (the guest has no DNS and no TLS).
pub fn parse_base(s: &str) -> Result<SocketAddr, String> {
    let rest =
        s.strip_prefix("http://").ok_or_else(|| format!("edge {s:?} is not http://<ip>:<port>"))?;
    rest.trim_end_matches('/').parse().map_err(|_| format!("edge {s:?} is not http://<ip>:<port>"))
}

/// Classify one HTTP exchange.
pub fn classify(status: u16, body: &[u8]) -> Reply {
    let v: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) if (200..300).contains(&status) => {
            return Reply::Silent(format!("HTTP {status} with a body that is not JSON"));
        }
        Err(_) => return Reply::Silent(format!("HTTP {status}")),
    };
    if status == 502 && v.get("error").and_then(Value::as_str) == Some("edge unreachable") {
        return Reply::Silent("edge unreachable".into());
    }
    if !(200..300).contains(&status) {
        let v =
            if v.is_object() { v } else { json!({"error": format!("HTTP {status}"), "body": v}) };
        return Reply::Refused(status, v);
    }
    if v.get("ok") == Some(&Value::Bool(false)) {
        return Reply::Refused(status, v);
    }
    Reply::Ok(v)
}

impl Edge {
    pub fn from_env() -> Result<Edge, String> {
        let base = std::env::var("OPENSWARM_EDGE")
            .unwrap_or_else(|_| format!("http://{}", openswarm_proto::GUEST_EDGE_ADDR));
        let home = std::env::var("HOME").unwrap_or_else(|_| "/work".into());
        Ok(Edge {
            addr: parse_base(&base)?,
            cursor_file: PathBuf::from(home).join(".openswarm").join("cursor"),
        })
    }

    /// The cursor where the agent last looked (0 before the first look).
    pub fn cursor(&self) -> u64 {
        std::fs::read_to_string(&self.cursor_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    /// The file the agent's `swarm` tool creates once it has made a world call that the world
    /// answered (`$HOME/.openswarm/called`). `swarm rehearse` reads it to tell a first episode
    /// that never played; the client owns the file, so it can only hide its own failure.
    pub fn called_file(&self) -> PathBuf {
        self.cursor_file.with_file_name("called")
    }

    /// Mark that a world call was answered (best effort).
    pub fn note_called(&self) {
        let f = self.called_file();
        if f.exists() {
            return;
        }
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&f, b"");
    }

    fn note_cursor(&self, v: &Value) {
        let Some(c) = v.get("cursor").and_then(Value::as_u64) else { return };
        if c <= self.cursor() {
            return;
        }
        if let Some(d) = self.cursor_file.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = self.cursor_file.with_extension("tmp");
        if std::fs::write(&tmp, c.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &self.cursor_file);
        }
    }

    pub fn call(&self, cmd: &Cmd) -> Reply {
        let Some((method, target, body)) = cli::request_of(cmd, self.cursor()) else {
            return Reply::Silent("not an edge command".into());
        };
        let wait = match cmd {
            Cmd::Wait { timeout_s, .. } => *timeout_s,
            _ => 0,
        };
        // An `act` early for its rate is held up to 6 s at the edge; a wait parks up to its
        // timeout.
        let timeout = Duration::from_secs(15 + wait);
        let body = body.map(|b| serde_json::to_vec(&b).expect("a Value always serialises"));
        let r = match http::request(
            self.addr,
            method,
            &target,
            &[],
            body.as_deref(),
            timeout,
            MAX_BODY,
        ) {
            Ok(r) => classify(r.status, &r.body),
            Err(e) => Reply::Silent(e.to_string()),
        };
        if let Reply::Ok(v) = &r {
            self.note_cursor(v);
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls() {
        assert_eq!(parse_base("http://127.0.0.1:4000").unwrap().port(), 4000);
        assert_eq!(parse_base("http://127.0.0.1:4100/").unwrap().port(), 4100);
        assert!(parse_base("https://127.0.0.1:4000").is_err());
        assert!(parse_base("http://edge.local:4000").is_err());
    }

    #[test]
    fn replies_are_classified() {
        assert_eq!(classify(200, br#"{"ok":true}"#), Reply::Ok(json!({"ok":true})));
        assert_eq!(
            classify(200, br#"{"ok":false,"error":"rate"}"#),
            Reply::Refused(200, json!({"ok":false,"error":"rate"}))
        );
        assert_eq!(
            classify(429, br#"{"error":"slow down"}"#),
            Reply::Refused(429, json!({"error":"slow down"}))
        );
        assert_eq!(
            classify(404, b"[]"),
            Reply::Refused(404, json!({"error":"HTTP 404","body":[]}))
        );
        assert_eq!(
            classify(502, br#"{"error":"edge unreachable"}"#),
            Reply::Silent("edge unreachable".into())
        );
        assert_eq!(
            classify(200, b"<html>"),
            Reply::Silent("HTTP 200 with a body that is not JSON".into())
        );
        assert_eq!(classify(500, b""), Reply::Silent("HTTP 500".into()));
    }
}
