//! The control socket (orchestrator only; a unix socket of mode 0600): open, close, state.

use std::sync::Arc;

use hyper::{body::Incoming, Method, Request};
use serde_json::Value;

use crate::{
    core::Handle,
    http::{body_error, error, json_out, read_body, Out},
};

/// The reason an operator's close gives when the body names none.
pub const OPERATOR: &str = "closed by the operator";
const MAX_BODY: usize = 4 * 1024;
const MAX_WHY: usize = 200;

/// The control API.
pub struct Control {
    /// Into the engine's thread.
    pub handle: Handle,
}

impl Control {
    /// Serve one request.
    pub async fn handle(self: Arc<Self>, req: Request<Incoming>) -> Out {
        let path = req.uri().path().to_string();
        let v = match (req.method(), path.as_str()) {
            (&Method::POST, "/control/open") => self.handle.call(|c| c.open()).await,
            (&Method::POST, "/control/close") => {
                let body = match read_body(req, MAX_BODY).await {
                    Ok(b) => b,
                    Err(e) => return body_error(e, MAX_BODY),
                };
                let why = match reason(&body) {
                    Ok(w) => w,
                    Err(e) => return error(400, e),
                };
                self.handle.call(move |c| c.close(&why)).await
            }
            (&Method::GET, "/control/state") => self.handle.call(|c| c.control_state()).await,
            (_, "/control/open" | "/control/close" | "/control/state") => {
                return error(405, "method not allowed")
            }
            _ => return error(404, "no such route"),
        };
        match v {
            Some(v) => json_out(200, &v),
            None => error(503, "the world server is stopping"),
        }
    }
}

/// The close reason from `{"why": "..."}` (an empty body means the operator's default): printable,
/// one line, ≤ 200 characters.
fn reason(body: &[u8]) -> Result<String, &'static str> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(OPERATOR.into());
    }
    let v: Value =
        serde_json::from_slice(body).map_err(|_| "the body must be {\"why\": \"...\"}")?;
    let why = match v.get("why") {
        None | Some(Value::Null) => return Ok(OPERATOR.into()),
        Some(Value::String(s)) => s,
        Some(_) => return Err("why must be a string"),
    };
    let clean: String =
        why.chars().map(|c| if c.is_control() { ' ' } else { c }).take(MAX_WHY).collect();
    let clean = clean.trim();
    Ok(if clean.is_empty() { OPERATOR.into() } else { clean.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_reasons_are_one_short_line() {
        assert_eq!(reason(b"").unwrap(), OPERATOR);
        assert_eq!(reason(br#"{"why":"  done\nnow "}"#).unwrap(), "done now");
        assert_eq!(reason(br#"{"why":null}"#).unwrap(), OPERATOR);
        assert_eq!(
            reason(format!(r#"{{"why":"{}"}}"#, "x".repeat(300)).as_bytes()).unwrap().len(),
            200
        );
        assert!(reason(br#"{"why":3}"#).is_err());
        assert!(reason(b"nope").is_err());
    }
}
