//! `swarm play --policy <p> [--moves n]`: the scripted client (`docs/RUST_GUEST.md` §2). Init
//! launches it as uid agent in an episode cgroup when the recipe's client is `scripted`; the runner
//! loop stays guest-local and asks init to start it. It plays the view's `stubMove` and blocks on
//! `swarm wait` between moves, ending after `moves` accepted actions or when the world closes. It
//! is a client like any other: nothing it prints is a fact, and the host learns what happened from
//! root's episode fact and the world's own record.

use crate::{
    cli::Cmd,
    edge::{Edge, Reply},
    prompt::WAKE_TOPICS,
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub const DEFAULT_MOVES: u64 = 3;
/// A client that cannot reach the world gives up after this many silent reads in a row.
const SILENT_LIMIT: u32 = 20;

fn state(v: &Value) -> &str {
    v.get("state").and_then(Value::as_str).unwrap_or("")
}

fn ready(v: &Value) -> Vec<String> {
    v.get("ready")
        .and_then(Value::as_array)
        .map_or(vec![], |a| a.iter().filter_map(|t| Some(t.as_str()?.into())).collect())
}

/// `(policy, moves)`; unknown flags and bad numbers are refused.
pub fn parse_args(args: &[String]) -> Result<(String, u64), String> {
    let (mut policy, mut moves) = ("greedy".to_string(), DEFAULT_MOVES);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--policy" => policy = it.next().cloned().ok_or("--policy needs a value")?,
            "--moves" => {
                moves =
                    it.next().and_then(|v| v.parse().ok()).ok_or("--moves needs a whole number")?
            }
            other => return Err(format!("swarm play: unknown argument {other:?}")),
        }
    }
    if policy.is_empty() ||
        policy.len() > 32 ||
        !policy.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
    {
        return Err(format!("swarm play: policy {policy:?} is not a plain name"));
    }
    Ok((policy, moves))
}

/// Play up to `moves` accepted actions; prints one JSON line on stdout and exits 0 (its exit,
/// output and the world's record are what the host reads, never this).
pub fn run(args: &[String]) -> i32 {
    let (_policy, moves) = match parse_args(args) {
        Ok(p) => p,
        Err(e) => {
            println!("{}", json!({"play": "bad arguments", "error": e}));
            return 2;
        }
    };
    let edge = match Edge::from_env() {
        Ok(e) => e,
        Err(e) => {
            println!("{}", json!({"play": "no edge", "error": e}));
            return 1;
        }
    };
    // generous: the game's close ends a scripted player, not this bound (a guest lifetime default,
    // 24 h)
    let deadline = Instant::now() + Duration::from_secs(24 * 3600);
    let (mut played, mut silent) = (0u64, 0u32);
    let why = loop {
        if Instant::now() >= deadline {
            break "deadline";
        }
        if played >= moves {
            break "moves spent";
        }
        let view = match edge.call(&Cmd::View) {
            Reply::Ok(v) | Reply::Refused(_, v) => {
                silent = 0;
                v
            }
            Reply::Silent(_) => {
                silent += 1;
                if silent >= SILENT_LIMIT {
                    break "world gone";
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        if state(&view) == "closed" {
            break "closed";
        }
        if let Some(m) = view.get("stubMove").filter(|m| m.is_object()) &&
            let Reply::Ok(_) = edge.call(&Cmd::Act(m.clone()))
        {
            played += 1;
        }
        let left = deadline.saturating_duration_since(Instant::now()).as_secs().clamp(1, 25);
        if let Reply::Ok(w) = edge.call(&(wait_cmd(WAKE_TOPICS, left))) &&
            ready(&w).iter().any(|t| t == "closed")
        {
            break "closed";
        }
    };
    println!("{}", json!({"play": true, "why": why, "moves": played}));
    0
}

fn wait_cmd(topics: &str, timeout_s: u64) -> Cmd {
    Cmd::Wait { topics: topics.split(',').map(String::from).collect(), timeout_s, since: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_parse_and_refuse() {
        assert_eq!(parse_args(&[]).unwrap(), ("greedy".into(), DEFAULT_MOVES));
        assert_eq!(
            parse_args(&["--policy".into(), "random".into(), "--moves".into(), "5".into()])
                .unwrap(),
            ("random".into(), 5)
        );
        assert!(parse_args(&["--moves".into(), "x".into()]).unwrap_err().contains("whole number"));
        assert!(parse_args(&["--policy".into(), "a b".into()]).unwrap_err().contains("plain name"));
        assert!(parse_args(&["--nope".into()]).unwrap_err().contains("unknown argument"));
    }
}
