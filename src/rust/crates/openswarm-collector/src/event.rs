//! One `openswarm.events/1` event (SPEC §5.1) and the text rules every event obeys: agent names,
//! the free-text cap and the scrub that keeps paths and addresses out of the stream.

use serde_json::{Map, Value};

/// Free text in any event is capped at this many bytes (SPEC §5.1).
pub const TEXT_CAP: usize = 256;
/// An action preview is capped at this many bytes (SPEC §5.3 `world.act`).
pub const PREVIEW_CAP: usize = 96;

/// The channel an event arrived on (SPEC §5.2). It decides `claimed_origin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// Guest facts: probes, timings, done, log lines.
    FactsSocket,
    /// World events from a native live world guest.
    WorldRelay,
    /// An agent's actions (`inputs.jsonl`).
    Inputs,
    /// World events from a dev world program the operator runs (`events.jsonl`, `stats.jsonl`,
    /// `final.json`).
    Events,
    /// Host-measured timings (`timings.jsonl` host lines).
    TimingsHost,
    /// Host lifecycle: VM and service states, host probes, the run's seal.
    Lifecycle,
    /// Model calls (`spend.jsonl`, `calls.jsonl`).
    Spend,
    /// Edge requests (`access.jsonl`).
    Access,
    /// Build and deploy events.
    Operator,
    /// Derived by the collector itself: `run.phase`, folds, the `clock` probe. Not in SPEC §5.2's
    /// table; labelled `host` because the collector is a host process.
    Collector,
}

impl Via {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Via::FactsSocket => "facts-socket",
            Via::WorldRelay => "world-relay",
            Via::Inputs => "inputs",
            Via::Events => "events",
            Via::TimingsHost => "timings:host",
            Via::Lifecycle => "lifecycle",
            Via::Spend => "spend",
            Via::Access => "access",
            Via::Operator => "operator",
            Via::Collector => "collector",
        }
    }

    /// `claimed_origin`, decided by the channel alone (SPEC §5.2).
    pub fn origin(self) -> &'static str {
        match self {
            Via::FactsSocket | Via::WorldRelay | Via::Inputs => "guest",
            _ => "host",
        }
    }
}

/// One event. `rid` and `host` are the collector's context and are added when it is written, so
/// two events compare equal regardless of which run they were read back from.
#[derive(Clone, Debug)]
pub struct Event {
    /// The stream position, from 1; 0 until the collector assigns it.
    pub seq: u64,
    /// The kind (SPEC §5.3).
    pub kind: String,
    /// Unix ms on the host's clock.
    pub t: i64,
    /// Game ms since the world opened, on world kinds.
    pub g: Option<i64>,
    /// The source's own numbers, unchanged, under the source's own field names.
    pub src: Map<String, Value>,
    /// The guest's uptime in ms, on guest facts that carry it.
    pub up: Option<i64>,
    /// The guest's wall clock, on guest facts that carry it.
    pub guest_t: Option<i64>,
    /// The channel; `None` only on events read back without one.
    pub via: Option<String>,
    /// `host` or `guest`, from `via`.
    pub origin: Option<String>,
    /// `agent-N`, on agent events.
    pub agent: Option<String>,
    /// The plan's slot for `agent`.
    pub slot: Option<u64>,
    /// The kind's own fields.
    pub data: Map<String, Value>,
    /// Derived from the sealed manifest (a stop or exit no record line said), so `t` is the
    /// manifest's, not a line's write time. Never written: an event read back has it false, and
    /// equality ignores it.
    pub from_seal: bool,
}

impl PartialEq for Event {
    fn eq(&self, o: &Event) -> bool {
        self.seq == o.seq &&
            self.kind == o.kind &&
            self.t == o.t &&
            self.g == o.g &&
            self.src == o.src &&
            self.up == o.up &&
            self.guest_t == o.guest_t &&
            self.via == o.via &&
            self.origin == o.origin &&
            self.agent == o.agent &&
            self.slot == o.slot &&
            self.data == o.data
    }
}

const ENVELOPE: [&str; 13] = [
    "seq",
    "kind",
    "rid",
    "host",
    "t",
    "g",
    "src",
    "up",
    "guestT",
    "via",
    "claimed_origin",
    "agent",
    "slot",
];

impl Event {
    /// A new event of `kind` at `t`, arriving on `via`.
    pub fn new(kind: &str, t: i64, via: Via) -> Event {
        Event {
            seq: 0,
            kind: kind.to_string(),
            t,
            g: None,
            src: Map::new(),
            up: None,
            guest_t: None,
            via: Some(via.as_str().to_string()),
            origin: Some(via.origin().to_string()),
            agent: None,
            slot: None,
            data: Map::new(),
            from_seal: false,
        }
    }

    /// Set one of the kind's fields (builder style).
    pub fn with(mut self, key: &str, v: impl Into<Value>) -> Event {
        self.data.insert(key.to_string(), v.into());
        self
    }

    /// Set a field only when `v` is present.
    pub fn with_opt(self, key: &str, v: Option<impl Into<Value>>) -> Event {
        match v {
            Some(v) => self.with(key, v),
            None => self,
        }
    }

    /// The JSON object written to the stream: the envelope in SPEC §5.1 order, then the kind's
    /// fields. Absent optional envelope fields are omitted, never null.
    pub fn to_json(&self, rid: &str, host: &str) -> Value {
        let mut m = Map::new();
        m.insert("seq".into(), self.seq.into());
        m.insert("kind".into(), self.kind.clone().into());
        m.insert("rid".into(), rid.into());
        m.insert("host".into(), host.into());
        m.insert("t".into(), self.t.into());
        if let Some(g) = self.g {
            m.insert("g".into(), g.into());
        }
        if !self.src.is_empty() {
            m.insert("src".into(), Value::Object(self.src.clone()));
        }
        if let Some(u) = self.up {
            m.insert("up".into(), u.into());
        }
        if let Some(u) = self.guest_t {
            m.insert("guestT".into(), u.into());
        }
        if let Some(v) = &self.via {
            m.insert("via".into(), v.clone().into());
        }
        if let Some(o) = &self.origin {
            m.insert("claimed_origin".into(), o.clone().into());
        }
        if let Some(a) = &self.agent {
            m.insert("agent".into(), a.clone().into());
        }
        if let Some(s) = self.slot {
            m.insert("slot".into(), s.into());
        }
        for (k, v) in &self.data {
            if !ENVELOPE.contains(&k.as_str()) {
                m.insert(k.clone(), v.clone());
            }
        }
        Value::Object(m)
    }

    /// Read an event back from its stream line. `None` when it is not an object with a `seq`,
    /// `kind` and `t`.
    pub fn from_json(v: &Value) -> Option<Event> {
        let o = v.as_object()?;
        let mut e = Event {
            seq: o.get("seq")?.as_u64()?,
            kind: o.get("kind")?.as_str()?.to_string(),
            t: o.get("t")?.as_i64()?,
            g: o.get("g").and_then(Value::as_i64),
            src: o.get("src").and_then(Value::as_object).cloned().unwrap_or_default(),
            up: o.get("up").and_then(Value::as_i64),
            guest_t: o.get("guestT").and_then(Value::as_i64),
            via: o.get("via").and_then(Value::as_str).map(String::from),
            origin: o.get("claimed_origin").and_then(Value::as_str).map(String::from),
            agent: o.get("agent").and_then(Value::as_str).map(String::from),
            slot: o.get("slot").and_then(Value::as_u64),
            data: Map::new(),
            from_seal: false,
        };
        for (k, v) in o {
            if !ENVELOPE.contains(&k.as_str()) {
                e.data.insert(k.clone(), v.clone());
            }
        }
        Some(e)
    }
}

/// `agent-N` from a producer's agent name: everything up to the last `/` is a namespace
/// (`local/agent-3` becomes `agent-3`). `None` for an empty name. Capped at 64 bytes.
pub fn agent_name(raw: &str) -> Option<String> {
    let s = raw.rsplit('/').next().unwrap_or(raw).trim();
    (!s.is_empty()).then(|| cap(s, 64))
}

/// `s` truncated to at most `n` bytes on a character boundary.
pub fn cap(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Keys that never leave the collector, at any depth of a copied value or a plan.
pub const DENY: [&str; 16] = [
    "key_file",
    "keyFile",
    "secret_file",
    "secretFile",
    "unix",
    "socket",
    "sockets",
    "endpoint",
    "upstream",
    "port",
    "path",
    "argv",
    "observer",
    "command",
    "key",
    "token",
];

/// Arrays copied into an event keep at most this many items.
pub const MAX_ITEMS: usize = 256;

/// Free text for an event: the `local/` namespace stripped, every path-like, address-like or
/// key-like token replaced (`<path>`, `<addr>`, `<secret>`), then capped at [`TEXT_CAP`]. Tokens
/// are split on whitespace, `=` and `:`, so `key_file=/Users/x` and `PATH=/a:/b` lose their paths.
/// Guest text can name anything; the stream never repeats a path, an endpoint, a port or a key
/// (SPEC §5.1, §7).
pub fn text(s: &str) -> String {
    let s = strip_ns(s);
    let mut out = String::with_capacity(s.len().min(TEXT_CAP + 8));
    for (i, word) in s.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let core = trim_punct(word);
        if core.contains("://") || is_addr(core.trim_end_matches(':')) {
            out.push_str("<addr>");
        } else {
            let mut seg = String::new();
            for c in word.chars() {
                if c == '=' || c == ':' {
                    out.push_str(scrub_seg(&seg));
                    out.push(c);
                    seg.clear();
                } else {
                    seg.push(c);
                }
            }
            out.push_str(scrub_seg(&seg));
        }
        if out.len() > TEXT_CAP {
            break;
        }
    }
    cap(&out, TEXT_CAP)
}

/// `s` without the `local/` agent namespace.
pub fn strip_ns(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains("local/") {
        s.replace("local/", "").into()
    } else {
        s.into()
    }
}

/// Scrub a copied value in place, at every depth: denied keys dropped, keys and strings through
/// [`text`] (keys capped at 64 bytes), arrays capped at [`MAX_ITEMS`].
pub fn scrub_value(v: &mut Value) {
    match v {
        Value::String(s) => *s = text(s),
        Value::Array(a) => {
            a.truncate(MAX_ITEMS);
            a.iter_mut().for_each(scrub_value);
        }
        Value::Object(m) => {
            let old = std::mem::take(m);
            for (k, mut x) in old {
                if DENY.contains(&k.as_str()) {
                    continue;
                }
                scrub_value(&mut x);
                m.insert(cap(&text(&k), 64), x);
            }
        }
        _ => {}
    }
}

/// Scrub every value an event copies (its kind's fields and `src`). An `edge.request`'s `path` is
/// an API route and is kept only when it looks like one.
pub fn scrub_event(e: &mut Event) {
    let edge = e.kind == "edge.request";
    for (k, mut v) in std::mem::take(&mut e.data) {
        if edge && k == "path" {
            e.data.insert(k, route(&v).into());
            continue;
        }
        if DENY.contains(&k.as_str()) {
            continue;
        }
        scrub_value(&mut v);
        if k == "preview" &&
            let Value::String(s) = &v
        {
            v = cap(s, PREVIEW_CAP).into();
        }
        e.data.insert(k, v);
    }
    let src = std::mem::take(&mut e.src);
    for (k, mut v) in src {
        scrub_value(&mut v);
        e.src.insert(k, v);
    }
}

fn route(v: &Value) -> String {
    let s = v.as_str().unwrap_or_default();
    let ok = s.starts_with('/') &&
        !s.contains("..") &&
        s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'));
    if ok {
        cap(s, 64)
    } else {
        "<path>".into()
    }
}

fn trim_punct(w: &str) -> &str {
    w.trim_matches(|c: char| {
        matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'')
    })
}

fn scrub_seg(seg: &str) -> &str {
    let core = trim_punct(seg);
    if core.is_empty() {
        return seg;
    }
    let pathy = core.starts_with('/') && core.len() > 1 ||
        core.starts_with("~/") ||
        core.starts_with("./") ||
        core.starts_with("../") ||
        [".sock", ".key", ".secret", ".pem", ".token"].iter().any(|x| core.ends_with(x));
    if pathy {
        return "<path>";
    }
    // a key the bundle's screen would replace (`screen::classify`) never survives in the live data
    // either: one rule for both (#8 A13)
    if crate::screen::classify(core) == Some(crate::screen::Kind::Key) {
        return "<secret>";
    }
    if is_addr(core) {
        return "<addr>";
    }
    seg
}

/// `1.2.3.4`, `1.2.3.4:80`, `host:8080`, `[::1]:80`: an address or an endpoint.
fn is_addr(w: &str) -> bool {
    let (host, port) = match w.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
        _ => (w, None),
    };
    let ipv4 = host.split('.').count() == 4 &&
        host.split('.')
            .all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()));
    ipv4 || (port.is_some() &&
        !host.is_empty() &&
        (host == "localhost" || host.contains('.') || host.starts_with('[')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_round_trips_in_order() {
        let mut e = Event::new("probe", 5, Via::FactsSocket).with("name", "x").with("ok", true);
        e.seq = 3;
        e.agent = Some("agent-1".into());
        e.slot = Some(1);
        e.src.insert("n".into(), 4.into());
        let v = e.to_json("r", "h");
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "seq",
                "kind",
                "rid",
                "host",
                "t",
                "src",
                "via",
                "claimed_origin",
                "agent",
                "slot",
                "name",
                "ok"
            ]
        );
        assert_eq!(v["claimed_origin"], "guest");
        assert_eq!(Event::from_json(&v).unwrap(), e);
    }

    #[test]
    fn names_and_text() {
        assert_eq!(agent_name("local/agent-3").as_deref(), Some("agent-3"));
        assert_eq!(agent_name("agent-3").as_deref(), Some("agent-3"));
        assert_eq!(agent_name(""), None);
        assert_eq!(cap("héllo", 2), "h");
        assert_eq!(
            text("/run/openswarm/facts.sock: Permission denied"),
            "<path>: Permission denied"
        );
        assert_eq!(text("1.1.1.1:443, 8.8.8.8:53 refused"), "<addr> <addr> refused");
        assert_eq!(text("GET 127.0.0.1:63577 x"), "GET <addr> x");
        assert_eq!(text("runner exited 0"), "runner exited 0");
        assert_eq!(text("key_file=/Users/x/.config/k ok"), "key_file=<path> ok");
        assert_eq!(text("path=/x:/y"), "path=<path>:<path>");
        assert_eq!(text("open x.sock: denied"), "open <path>: denied");
        assert_eq!(text("tag sk-abcdefghijklmnopqrstuvwx"), "tag <secret>");
        // the screen's length, 12 characters, not 20
        let short_key = format!("{}-test-0123-4567", "sk");
        assert_eq!(text(&format!("tag {short_key}")), "tag <secret>");
        assert_eq!(text("local/agent-3 at  https://h.example:443/v1"), "agent-3 at <addr>");
        assert_eq!(
            text("sha256:0b31af openswarm-guest:nanocodex"),
            "sha256:0b31af openswarm-guest:nanocodex"
        );
        let mut v = serde_json::json!({"scores": {"local/agent-1": 3}, "key_file": "/k",
            "params": {"note": "PATH=/a:/b", "list": ["/etc/passwd"]}});
        scrub_value(&mut v);
        assert_eq!(
            v,
            serde_json::json!({"scores": {"agent-1": 3},
            "params": {"note": "PATH=<path>:<path>", "list": ["<path>"]}})
        );
        assert_eq!(text(&"a".repeat(400)).len(), TEXT_CAP);
    }
}
