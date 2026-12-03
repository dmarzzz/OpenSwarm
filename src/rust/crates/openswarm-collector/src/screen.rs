//! Screening a record file for the archive bundle (ADR-0006, #8 A2). A record's producers write
//! host paths to the provider key, the edge secret, their sockets and the world's observer
//! endpoint into their configs, proofs and logs. Those values are replaced before a record file
//! becomes a `record/` member, by a fixed token, and every replacement is counted into
//! `bundle.json` so a reader knows what was removed and from where.
//!
//! The rules work on tokens (runs of non-blank, non-quote text) so that a path inside a longer
//! value (`/tmp/os-1/facts/agent-1/facts.sock: removed`) loses only the path. They are
//! deliberately broad: an absolute path that names a key, a secret or a socket, a directory of
//! keys or secrets, a loopback or wildcard `host:port` endpoint, a `unix:` or `tcp://` endpoint,
//! and anything shaped like a provider key (`sk-...`). What they never touch: ordinary host paths
//! such as a world program's argv, which the record needs and which name no secret.
//!
//! JSON documents and JSONL lines are parsed, screened value by value and written back only when
//! something changed, so an untouched member stays byte for byte the record's file and keeps the
//! manifest's digest. Other text is screened line by line.

use std::io::{self, BufRead, Write};

use serde_json::{Map, Value};

/// The token a redacted path or endpoint becomes.
pub const PATH_TOKEN: &str = "<redacted:path>";
/// The token a redacted key becomes.
pub const KEY_TOKEN: &str = "<redacted:key>";

/// What a replaced value was.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A path to a key, secret or socket, or an endpoint.
    Path,
    /// Key material.
    Key,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Path => "path",
            Kind::Key => "key",
        }
    }

    fn token(self) -> &'static str {
        match self {
            Kind::Path => PATH_TOKEN,
            Kind::Key => KEY_TOKEN,
        }
    }
}

/// Replacements made in one member, counted per JSON key (`None` for text) and kind.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Replacements {
    pub counts: Vec<(Option<String>, Kind, u64)>,
}

impl Replacements {
    fn add(&mut self, key: Option<&str>, kind: Kind) {
        if let Some(c) =
            self.counts.iter_mut().find(|(k, kd, _)| k.as_deref() == key && *kd == kind)
        {
            c.2 += 1;
        } else {
            self.counts.push((key.map(String::from), kind, 1));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    /// As `bundle.json` lists them: `[{key, kind, count}]`.
    pub fn to_json(&self) -> Vec<Value> {
        self.counts
            .iter()
            .map(|(k, kind, n)| serde_json::json!({"key": k, "kind": kind.as_str(), "count": n}))
            .collect()
    }
}

/// How a member's bytes are screened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// One JSON document.
    Json,
    /// One JSON document per line.
    Jsonl,
    /// Anything else, line by line.
    Text,
}

impl Format {
    /// The format a member name implies.
    pub fn of(name: &str) -> Format {
        if name.ends_with(".jsonl") {
            Format::Jsonl
        } else if name.ends_with(".json") {
            Format::Json
        } else {
            Format::Text
        }
    }
}

/// Characters that end a token.
fn is_boundary(c: char) -> bool {
    c.is_whitespace() ||
        matches!(
            c,
            '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '='
        )
}

/// The kind of secret `token` is, if any. Trailing `:` and `.` are not part of the token.
pub fn classify(token: &str) -> Option<Kind> {
    let t = token.trim_end_matches([':', '.']);
    if t.is_empty() {
        return None;
    }
    if t.starts_with("sk-") && t.len() >= 12 {
        return Some(Kind::Key);
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("unix:") || lower.starts_with("tcp://") {
        return Some(Kind::Path);
    }
    if let Some(at) = lower.rfind(':') &&
        lower[at + 1..].len() <= 5 &&
        !lower[at + 1..].is_empty() &&
        lower[at + 1..].bytes().all(|b| b.is_ascii_digit())
    {
        let host = lower[..at].trim_start_matches("http://").trim_start_matches("https://");
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let dotted = host.split('.').count() == 4 &&
            host.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        if dotted || host == "localhost" || host == "::1" || host == "::" {
            return Some(Kind::Path);
        }
    }
    if !(lower.starts_with('/') || lower.starts_with("~/")) {
        return None;
    }
    let last = lower.rsplit('/').next().unwrap_or("");
    let named_secret =
        [".sock", ".socket", ".key", ".secret", ".pem"].iter().any(|s| last.ends_with(s));
    let in_secret_dir = ["/secrets/", "/keys/", "-keys/", "/secret/", "/private/edge"]
        .iter()
        .any(|d| lower.contains(d));
    (named_secret || in_secret_dir).then_some(Kind::Path)
}

/// Screen one string: every token that [`classify`] names is replaced by its kind's token, the
/// rest kept. `None` when nothing changed.
pub fn screen_str(s: &str, key: Option<&str>, reps: &mut Replacements) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut changed = false;
    let mut rest = s;
    while !rest.is_empty() {
        let start = rest.find(|c: char| !is_boundary(c));
        let Some(start) = start else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(is_boundary).unwrap_or(rest.len());
        let token = &rest[..end];
        match classify(token) {
            Some(kind) => {
                let keep = token.len() - token.trim_end_matches([':', '.']).len();
                out.push_str(kind.token());
                out.push_str(&token[token.len() - keep..]);
                reps.add(key, kind);
                changed = true;
            }
            None => out.push_str(token),
        }
        rest = &rest[end..];
    }
    changed.then_some(out)
}

/// Screen every string in `v` in place, counting under the nearest object key.
pub fn screen_value(v: &mut Value, key: Option<&str>, reps: &mut Replacements) {
    match v {
        Value::String(s) => {
            if let Some(n) = screen_str(s, key, reps) {
                *s = n;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| screen_value(x, key, reps)),
        Value::Object(m) => screen_map(m, reps),
        _ => {}
    }
}

fn screen_map(m: &mut Map<String, Value>, reps: &mut Replacements) {
    for (k, x) in m.iter_mut() {
        screen_value(x, Some(k), reps);
    }
}

/// Screen `input` as `format` into `out`. A JSON document that does not parse, or a JSONL line
/// that does not, is screened as text instead, never dropped. Bounded by one line (or one
/// document) at a time.
pub fn screen(
    format: Format,
    input: impl BufRead,
    mut out: impl Write,
) -> io::Result<Replacements> {
    let mut reps = Replacements::default();
    match format {
        Format::Json => {
            let mut all = Vec::new();
            let mut input = input;
            input.read_to_end(&mut all)?;
            match serde_json::from_slice::<Value>(&all) {
                Ok(mut v) => {
                    let before = reps.counts.len();
                    screen_value(&mut v, None, &mut reps);
                    if reps.counts.len() == before {
                        out.write_all(&all)?;
                    } else {
                        let mut b = serde_json::to_vec_pretty(&v)?;
                        b.push(b'\n');
                        out.write_all(&b)?;
                    }
                }
                Err(_) => screen_text(&all, &mut reps, &mut out)?,
            }
        }
        Format::Jsonl | Format::Text => {
            let mut line = Vec::new();
            let mut input = input;
            loop {
                line.clear();
                if input.read_until(b'\n', &mut line)? == 0 {
                    break;
                }
                let parsed = (format == Format::Jsonl)
                    .then(|| serde_json::from_slice::<Value>(&line).ok())
                    .flatten();
                match parsed {
                    Some(mut v) => {
                        let before = reps.counts.iter().map(|c| c.2).sum::<u64>();
                        screen_value(&mut v, None, &mut reps);
                        if reps.counts.iter().map(|c| c.2).sum::<u64>() == before {
                            out.write_all(&line)?;
                        } else {
                            out.write_all(v.to_string().as_bytes())?;
                            if line.ends_with(b"\n") {
                                out.write_all(b"\n")?;
                            }
                        }
                    }
                    None => screen_text(&line, &mut reps, &mut out)?,
                }
            }
        }
    }
    out.flush()?;
    Ok(reps)
}

fn screen_text(bytes: &[u8], reps: &mut Replacements, out: &mut impl Write) -> io::Result<()> {
    match std::str::from_utf8(bytes) {
        Ok(s) => match screen_str(s, None, reps) {
            Some(n) => out.write_all(n.as_bytes()),
            None => out.write_all(bytes),
        },
        // not text: kept as it is (a record file is JSON, TOML, Markdown or a log)
        Err(_) => out.write_all(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_keys_sockets_endpoints_and_nothing_else() {
        for t in [
            "/home/operator/.config/lab-keys/openai.key",
            "~/.config/lab-keys/openai.key",
            "/private/tmp/os-454281a1c3ce/facts/agent-1/facts.sock:",
            "/run/openswarm/facts.sock:",
            "/var/lib/openswarm/r1/secrets/provider.key",
            "/tmp/os-1/private/edge.secret",
            "127.0.0.1:63577",
            "http://127.0.0.1:8790",
            "localhost:8790",
            "[::1]:8790",
            "unix:/tmp/x.sock",
            "tcp://10.0.0.1:1",
        ] {
            assert_eq!(classify(t), Some(Kind::Path), "{t}");
        }
        assert_eq!(classify("sk-proj-ABCDEFGHIJKLMNOP"), Some(Kind::Key));
        for t in [
            "/home/operator/.local/bin/uv",
            "/home/operator/OpenSwarm-claude/py/openswarm",
            "logs/edge.log",
            "agent-7",
            "sk-",
            "2026-10-16T14:30:00Z",
            "12:34",
            "market-8",
            "",
        ] {
            assert_eq!(classify(t), None, "{t}");
        }
    }

    #[test]
    fn screens_inside_values_and_counts_per_key() {
        let mut reps = Replacements::default();
        let s = screen_str("/tmp/os-1/facts/agent-1/facts.sock: removed", Some("stops"), &mut reps);
        assert_eq!(s.as_deref(), Some("<redacted:path>: removed"));
        let mut v = serde_json::json!({
            "key_file": "/home/o/.config/lab-keys/openai.key",
            "argv": ["/home/o/.local/bin/uv", "run"],
            "observer": "127.0.0.1:63577",
            "nested": {"token": "Bearer sk-live-0123456789abcdef", "n": 1}
        });
        screen_value(&mut v, None, &mut reps);
        assert_eq!(v["key_file"], PATH_TOKEN);
        assert_eq!(v["argv"][0], "/home/o/.local/bin/uv");
        assert_eq!(v["observer"], PATH_TOKEN);
        assert_eq!(v["nested"]["token"], format!("Bearer {KEY_TOKEN}"));
        let mut c = reps.counts.clone();
        c.sort();
        assert_eq!(
            c,
            vec![
                (Some("key_file".into()), Kind::Path, 1),
                (Some("observer".into()), Kind::Path, 1),
                (Some("stops".into()), Kind::Path, 1),
                (Some("token".into()), Kind::Key, 1),
            ]
        );
    }

    #[test]
    fn an_untouched_document_keeps_its_bytes_and_jsonl_is_screened_per_line() {
        let doc = b"{\n  \"a\": \"/usr/bin/python3\"\n}\n";
        let mut out = Vec::new();
        let reps = screen(Format::Json, &doc[..], &mut out).unwrap();
        assert!(reps.is_empty());
        assert_eq!(out, doc);
        let lines = b"{\"k\":\"agent-1\"}\n{\"k\":\"/run/openswarm/facts.sock: gone\"}\nnot json /x/keys/a.key\n";
        let mut out = Vec::new();
        let reps = screen(Format::Jsonl, &lines[..], &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "{\"k\":\"agent-1\"}\n{\"k\":\"<redacted:path>: gone\"}\nnot json <redacted:path>\n"
        );
        assert_eq!(reps.counts.len(), 2);
        let mut out = Vec::new();
        let reps =
            screen(Format::Text, &b"key_file = \"~/.config/lab-keys/openai.key\"\n"[..], &mut out)
                .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "key_file = \"<redacted:path>\"\n");
        assert_eq!(reps.counts, vec![(None, Kind::Path, 1)]);
    }
}
