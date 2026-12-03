//! The agent API on the world socket (SPEC §4.1): only the edge connects, and every request must
//! carry a valid edge tag. Routes `/world/{rules,view,act,messages,wait}` and MCP at `/mcp`, both
//! mapping to the same operations.

use std::{
    sync::{atomic::Ordering, Arc},
    time::Instant,
};

use hyper::{body::Incoming, header::HeaderValue, Method, Request};
use openswarm_proto::TOPICS;
use serde_json::{json, Map, Value};

use crate::{
    core::{Handle, Reply, Shared, WaitQuery, MAX_WAIT_MS},
    http::{body_error, error, get, identify, json_out, query, read_body, Out},
    mcp,
};

/// The largest action body.
pub const MAX_ACT: usize = 2 * 1024;
/// The largest body on any other route (`/mcp`), as the edge caps world routes.
pub const MAX_BODY: usize = 4 * 1024;
/// Most topics one wait may name.
const MAX_TOPICS: usize = 8;

/// The agent API.
pub struct AgentApi {
    /// Into the engine's thread.
    pub handle: Handle,
    /// Shared state.
    pub shared: Arc<Shared>,
    /// The run's edge secret.
    pub secret: Vec<u8>,
}

/// Arguments by name: a query string's pairs, or an MCP call's arguments.
pub type Args = Vec<(String, String)>;

fn stopping() -> Reply {
    (503, json!({"ok": false, "error": "the world server is stopping"}))
}

/// A reply as HTTP; a 429 says when to retry.
pub fn reply_out((status, v): Reply) -> Out {
    let mut r = json_out(status, &v);
    if status == 429 {
        r.headers_mut().insert("retry-after", HeaderValue::from_static("1"));
    }
    r
}

impl AgentApi {
    /// Serve one request.
    pub async fn handle(self: Arc<Self>, req: Request<Incoming>) -> Out {
        let received = Instant::now();
        self.shared.requests.fetch_add(1, Ordering::Relaxed);
        let Some((who, request)) = identify(&self.secret, req.headers()) else {
            return error(401, "missing or invalid edge tag");
        };
        let Some(agent) = self.agent(&who) else {
            return error(403, "not an agent of this world");
        };
        let path = req.uri().path().to_string();
        let q = query(req.uri().query());
        let reply = match (req.method(), path.as_str()) {
            (&Method::GET, "/world/rules") => self.rules(agent).await,
            (&Method::GET, "/world/view") => self.view(agent, &q).await,
            (&Method::POST, "/world/act") => match read_body(req, MAX_ACT).await {
                Ok(b) => {
                    let body = serde_json::from_slice(&b).unwrap_or(Value::Null);
                    self.act(agent, body, received, Some(request)).await
                }
                Err(e) => return body_error(e, MAX_ACT),
            },
            (&Method::GET, "/world/messages") => self.messages(agent, &q).await,
            (&Method::GET, "/world/wait") => self.wait(agent, &q).await,
            (&Method::POST, "/mcp") => match read_body(req, MAX_BODY).await {
                Ok(b) => return mcp::handle(&self, agent, &b, received, Some(request)).await,
                Err(e) => return body_error(e, MAX_BODY),
            },
            (
                _,
                "/mcp" | "/world/rules" | "/world/view" | "/world/act" | "/world/messages" |
                "/world/wait",
            ) => {
                return error(405, "method not allowed");
            }
            _ => return error(404, "no such route"),
        };
        reply_out(reply)
    }

    /// The game's id for the edge's agent: the id itself, or `<box>/<name>` on box `local` (SPEC
    /// §3.2).
    fn agent(&self, who: &str) -> Option<String> {
        if self.shared.agents.contains(who) {
            return Some(who.to_string());
        }
        who.strip_prefix("local/").filter(|a| self.shared.agents.contains(*a)).map(str::to_string)
    }

    /// `rules`.
    pub async fn rules(&self, agent: String) -> Reply {
        self.handle.call(move |c| (200, c.rules(&agent))).await.unwrap_or_else(stopping)
    }

    /// `view?since_msg=`.
    pub async fn view(&self, agent: String, a: &Args) -> Reply {
        let since_msg = match int(a, "since_msg") {
            Ok(v) => v.map(|v| v.max(0)),
            Err(r) => return r,
        };
        self.handle.call(move |c| (200, c.view(&agent, since_msg))).await.unwrap_or_else(stopping)
    }

    /// `act` with a body (anything that is not a JSON object is refused by the engine, and
    /// recorded). `req` is the edge's authenticated request id, recorded on the input.
    pub async fn act(
        &self,
        agent: String,
        body: Value,
        received: Instant,
        req: Option<String>,
    ) -> Reply {
        self.handle
            .defer(move |c, tx| c.act(&agent, body, received, req, tx))
            .await
            .unwrap_or_else(stopping)
    }

    /// `messages?since=&limit=&from=&channel=`.
    pub async fn messages(&self, agent: String, a: &Args) -> Reply {
        let (since, limit) = match (int(a, "since"), int(a, "limit")) {
            (Ok(s), Ok(l)) => (s.unwrap_or(0), l),
            (Err(r), _) | (_, Err(r)) => return r,
        };
        let from = get(a, "from").map(str::to_string);
        let channel = get(a, "channel").map(str::to_string);
        self.handle
            .call(move |c| {
                (200, c.messages(&agent, since, limit, from.as_deref(), channel.as_deref()))
            })
            .await
            .unwrap_or_else(stopping)
    }

    /// `wait?since=&topics=a,b&since_msg=&timeout_s=`.
    pub async fn wait(&self, agent: String, a: &Args) -> Reply {
        let q = match wait_query(a) {
            Ok(q) => q,
            Err(r) => return r,
        };
        self.handle.defer(move |c, tx| c.wait(&agent, q, tx)).await.unwrap_or_else(stopping)
    }
}

fn bad(why: String) -> Reply {
    (400, json!({"ok": false, "error": why}))
}

fn int(a: &Args, key: &str) -> Result<Option<i64>, Reply> {
    match get(a, key) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| bad(format!("{key} must be a whole number"))),
    }
}

fn wait_query(a: &Args) -> Result<WaitQuery, Reply> {
    let mut topics: Vec<String> = Vec::new();
    for t in get(a, "topics")
        .unwrap_or("mine,messages")
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        if !TOPICS.contains(&t) {
            let shown: String = t.chars().take(24).collect();
            return Err(bad(format!("unknown topic {shown:?}; topics: {}", TOPICS.join(", "))));
        }
        if !topics.iter().any(|x| x == t) {
            topics.push(t.to_string());
        }
    }
    if topics.is_empty() || topics.len() > MAX_TOPICS {
        return Err(bad(format!("name 1 to {MAX_TOPICS} topics: {}", TOPICS.join(", "))));
    }
    let since = match int(a, "since")? {
        Some(s) if s < 0 => return Err(bad("since must be an event cursor (0 or more)".into())),
        s => s.map(|s| s as u64),
    };
    let since_msg = int(a, "since_msg")?.map(|v| v.max(0));
    let timeout_ms = match get(a, "timeout_s") {
        None => MAX_WAIT_MS,
        Some(v) => match v.trim().parse::<f64>() {
            Ok(s) if s.is_finite() => (s.clamp(0.0, MAX_WAIT_MS as f64 / 1000.0) * 1000.0) as u64,
            _ => return Err(bad("timeout_s must be a number of seconds".into())),
        },
    };
    Ok(WaitQuery { since, topics, since_msg, timeout_ms })
}

/// MCP arguments as named strings (numbers as written, lists joined with commas), so both doors
/// parse alike.
pub fn args_of(v: &Map<String, Value>) -> Args {
    v.iter()
        .filter_map(|(k, v)| {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Array(a) => a
                    .iter()
                    .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string))
                    .collect::<Vec<_>>()
                    .join(","),
                Value::Null => return None,
                other => other.to_string(),
            };
            Some((k.clone(), s))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> Args {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn wait_query_checks_topics_and_bounds() {
        let q = wait_query(&args(&[])).ok().unwrap();
        assert_eq!(q.topics, ["mine", "messages"]);
        assert_eq!(q.timeout_ms, MAX_WAIT_MS);
        let q = wait_query(&args(&[
            ("topics", "board,board,mine"),
            ("timeout_s", "99"),
            ("since", "4"),
        ]))
        .ok()
        .unwrap();
        assert_eq!(q.topics, ["board", "mine"]);
        assert_eq!(q.timeout_ms, MAX_WAIT_MS);
        assert_eq!(q.since, Some(4));
        let Err((400, e)) = wait_query(&args(&[("topics", "mine,nope")])) else { panic!() };
        assert!(e["error"].as_str().unwrap().starts_with("unknown topic \"nope\""));
        assert!(wait_query(&args(&[("since", "-1")])).is_err());
        assert!(wait_query(&args(&[("timeout_s", "NaN")])).is_err());
        assert_eq!(wait_query(&args(&[("timeout_s", "0.5")])).ok().unwrap().timeout_ms, 500);
    }

    #[test]
    fn mcp_arguments_read_like_a_query() {
        let m = json!({"topics": ["mine", "board"], "since": 3, "x": null, "t": "a"});
        let a = args_of(m.as_object().unwrap());
        assert_eq!(get(&a, "topics"), Some("mine,board"));
        assert_eq!(get(&a, "since"), Some("3"));
        assert_eq!(get(&a, "x"), None);
    }
}
