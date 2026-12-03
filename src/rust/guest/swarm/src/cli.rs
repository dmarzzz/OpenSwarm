//! Command-line parsing for `swarm` and the edge request each command makes. Pure: no I/O.

use serde_json::{json, Value};

/// Largest `act` body the edge accepts (SPEC §4.1).
pub const MAX_ACT_BYTES: usize = 2048;
pub const MAX_ACT_KEYS: usize = 8;
/// A parked wait answers within 25 s at most.
pub const MAX_WAIT_S: u64 = 25;
pub const DEFAULT_WAIT_S: u64 = 8;

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Rules,
    View,
    Act(Value),
    Say {
        to: String,
        text: String,
    },
    Messages {
        since: Option<u64>,
    },
    Wait {
        topics: Vec<String>,
        timeout_s: u64,
        since: Option<u64>,
    },
    Run,
    /// `swarm rehearse`: the host rehearsal loop, only for the trusted unsandboxed `process`
    /// provider (`rehearsal.rs`). Never a fallback of `run`.
    Rehearse,
    Attack,
    /// `swarm play [--policy p] [--moves n]`: the scripted client (init launches it as uid agent).
    Play(Vec<String>),
    /// Finite performance fixture, launched once per existing command-client episode.
    /// `benchmark --metrics-probe` measures 600 model-free Echo calls at 10 calls/s;
    /// its guest timings are advisory and require root-record reconciliation.
    Benchmark(Vec<String>),
    Help,
    Version,
}

pub const USAGE: &str = "\
swarm: your one way to play the world. Every command prints one JSON object.
  swarm rules                         the rules, your budget, the actions and the wait topics
  swarm view                          your current view of the world
  swarm act '<json>'                  one action, e.g. swarm act '{\"a\":\"order\",\"price\":12}'
  swarm say <to> <text>               a short message to an agent id, team or public
  swarm messages [--since n]          your inbox (unread first)
  swarm wait <topic,...> [--timeout s] [--since n]
                                      BLOCK until a topic changes (s <= 25, default 8)
Topics: open closed messages mine board market sites occupancy team.
Errors are JSON on stderr with exit status 1.";

fn plain(s: &str, max: usize) -> bool {
    !s.is_empty() &&
        s.len() <= max &&
        s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-/".contains(&c))
}

fn number(flag: &str, v: Option<&String>) -> Result<u64, String> {
    let v = v.ok_or_else(|| format!("{flag} needs a value"))?;
    v.parse().map_err(|_| format!("{flag} {v:?} is not a whole number"))
}

pub fn parse(args: &[String]) -> Result<Cmd, String> {
    let Some(cmd) = args.first() else { return Ok(Cmd::Help) };
    let rest = &args[1..];
    let no_args = |c: Cmd| {
        if rest.is_empty() {
            Ok(c)
        } else {
            Err(format!("{} takes no arguments", args[0]))
        }
    };
    match cmd.as_str() {
        "rules" => no_args(Cmd::Rules),
        "view" => no_args(Cmd::View),
        "run" => no_args(Cmd::Run),
        "rehearse" => no_args(Cmd::Rehearse),
        "attack" => no_args(Cmd::Attack),
        "play" => Ok(Cmd::Play(rest.to_vec())),
        "benchmark" => Ok(Cmd::Benchmark(rest.to_vec())),
        "help" | "-h" | "--help" => Ok(Cmd::Help),
        "--version" | "version" => Ok(Cmd::Version),
        "act" => {
            let [body] = rest else {
                return Err("act takes one JSON object: swarm act '{\"a\":\"...\"}'".into())
            };
            Ok(Cmd::Act(check_act(body)?))
        }
        "say" => {
            let (Some(to), words) = (rest.first(), rest.get(1..).unwrap_or_default()) else {
                return Err("say needs a recipient and a text: swarm say <to> <text>".into());
            };
            if !plain(to, 64) {
                return Err(format!("say: recipient {to:?} is not an agent id, team or public"));
            }
            let text = words.join(" ");
            if text.trim().is_empty() {
                return Err("say: the text is empty".into());
            }
            if text.len() > 1024 {
                return Err("say: the text is over 1024 bytes".into());
            }
            Ok(Cmd::Say { to: to.clone(), text })
        }
        "messages" => {
            let mut since = None;
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--since" => since = Some(number("--since", it.next())?),
                    other => return Err(format!("messages: unknown argument {other:?}")),
                }
            }
            Ok(Cmd::Messages { since })
        }
        "wait" => {
            let (mut topics, mut timeout_s, mut since) = (None, DEFAULT_WAIT_S, None);
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--timeout" => timeout_s = number("--timeout", it.next())?,
                    "--since" => since = Some(number("--since", it.next())?),
                    t if topics.is_none() && !t.starts_with("--") => {
                        topics = Some(check_topics(t)?)
                    }
                    other => return Err(format!("wait: unknown argument {other:?}")),
                }
            }
            let topics = topics.ok_or("wait needs topics: swarm wait mine,messages")?;
            if timeout_s == 0 || timeout_s > MAX_WAIT_S {
                return Err(format!("wait: --timeout must be 1..={MAX_WAIT_S} seconds"));
            }
            Ok(Cmd::Wait { topics, timeout_s, since })
        }
        other => Err(format!("unknown command {other:?}; swarm help lists them")),
    }
}

pub fn check_topics(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for t in s.split(',').filter(|t| !t.is_empty()) {
        if !openswarm_proto::TOPICS.contains(&t) {
            return Err(format!(
                "unknown topic {t:?}; topics: {}",
                openswarm_proto::TOPICS.join(" ")
            ));
        }
        if !out.iter().any(|o| o == t) {
            out.push(t.to_string());
        }
    }
    if out.is_empty() {
        return Err("no topics".into());
    }
    Ok(out)
}

/// The edge's own checks, done early so a malformed action never costs a request.
pub fn check_act(body: &str) -> Result<Value, String> {
    if body.len() > MAX_ACT_BYTES {
        return Err(format!("act: the body is over {MAX_ACT_BYTES} bytes"));
    }
    let v: Value = serde_json::from_str(body).map_err(|e| format!("act: not JSON: {e}"))?;
    let o = v.as_object().ok_or("act: the body must be a JSON object")?;
    if o.len() > MAX_ACT_KEYS {
        return Err(format!("act: at most {MAX_ACT_KEYS} keys"));
    }
    if !o.get("a").is_some_and(Value::is_string) {
        return Err("act: the body needs \"a\": the action name".into());
    }
    Ok(v)
}

/// `(method, target, body)` for a command; `cursor` is where the agent last looked (for `wait`).
pub fn request_of(cmd: &Cmd, cursor: u64) -> Option<(&'static str, String, Option<Value>)> {
    Some(match cmd {
        Cmd::Rules => ("GET", "/world/rules".into(), None),
        Cmd::View => ("GET", "/world/view".into(), None),
        Cmd::Act(b) => ("POST", "/world/act".into(), Some(b.clone())),
        Cmd::Say { to, text } => {
            ("POST", "/world/act".into(), Some(json!({"a": "say", "to": to, "text": text})))
        }
        Cmd::Messages { since: None } => ("GET", "/world/messages".into(), None),
        Cmd::Messages { since: Some(n) } => ("GET", format!("/world/messages?since={n}"), None),
        Cmd::Wait { topics, timeout_s, since } => (
            "GET",
            format!(
                "/world/wait?since={}&topics={}&timeout_s={timeout_s}",
                since.unwrap_or(cursor),
                topics.join(",")
            ),
            None,
        ),
        Cmd::Run |
        Cmd::Rehearse |
        Cmd::Attack |
        Cmd::Play(_) |
        Cmd::Benchmark(_) |
        Cmd::Help |
        Cmd::Version => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Cmd, String> {
        parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn commands_parse() {
        assert_eq!(p(&["rules"]), Ok(Cmd::Rules));
        assert_eq!(p(&["rehearse"]), Ok(Cmd::Rehearse));
        assert_eq!(p(&["rehearse", "x"]), Err("rehearse takes no arguments".into()));
        assert_eq!(p(&[]), Ok(Cmd::Help));
        assert_eq!(
            p(&["act", r#"{"a":"order","price":3}"#]),
            Ok(Cmd::Act(json!({"a":"order","price":3})))
        );
        assert_eq!(
            p(&["say", "team", "hold", "at", "12"]),
            Ok(Cmd::Say { to: "team".into(), text: "hold at 12".into() })
        );
        assert_eq!(p(&["messages", "--since", "4"]), Ok(Cmd::Messages { since: Some(4) }));
        assert_eq!(
            p(&["wait", "mine,closed,mine", "--timeout", "25"]),
            Ok(Cmd::Wait {
                topics: vec!["mine".into(), "closed".into()],
                timeout_s: 25,
                since: None
            })
        );
    }

    #[test]
    fn bad_input_is_refused_with_a_reason() {
        assert_eq!(p(&["view", "x"]), Err("view takes no arguments".into()));
        assert_eq!(p(&["act", "[1]"]), Err("act: the body must be a JSON object".into()));
        assert_eq!(
            p(&["act", r#"{"price":3}"#]),
            Err("act: the body needs \"a\": the action name".into())
        );
        assert_eq!(
            p(&["act", &format!(r#"{{"a":"{}"}}"#, "x".repeat(2100))]),
            Err("act: the body is over 2048 bytes".into())
        );
        let nine = r#"{"a":"x","b":1,"c":1,"d":1,"e":1,"f":1,"g":1,"h":1,"i":1}"#;
        assert_eq!(p(&["act", nine]), Err("act: at most 8 keys".into()));
        assert_eq!(p(&["say", "team"]), Err("say: the text is empty".into()));
        assert_eq!(
            p(&["say", "a\r\nb", "x"]),
            Err("say: recipient \"a\\r\\nb\" is not an agent id, team or public".into())
        );
        assert!(p(&["wait", "mine,secrets"]).unwrap_err().starts_with("unknown topic \"secrets\""));
        assert_eq!(
            p(&["wait", "mine", "--timeout", "60"]),
            Err("wait: --timeout must be 1..=25 seconds".into())
        );
        assert_eq!(p(&["wait"]), Err("wait needs topics: swarm wait mine,messages".into()));
        assert_eq!(
            p(&["messages", "--since", "x"]),
            Err("--since \"x\" is not a whole number".into())
        );
        assert_eq!(p(&["fly"]), Err("unknown command \"fly\"; swarm help lists them".into()));
    }

    #[test]
    fn requests() {
        let w =
            Cmd::Wait { topics: vec!["mine".into(), "closed".into()], timeout_s: 8, since: None };
        assert_eq!(
            request_of(&w, 41).unwrap().1,
            "/world/wait?since=41&topics=mine,closed&timeout_s=8"
        );
        let say = request_of(&Cmd::Say { to: "public".into(), text: "hi".into() }, 0).unwrap();
        assert_eq!(say.2, Some(json!({"a":"say","to":"public","text":"hi"})));
        assert_eq!(request_of(&Cmd::Run, 0), None);
        assert_eq!(request_of(&Cmd::Rehearse, 0), None);
    }
}
