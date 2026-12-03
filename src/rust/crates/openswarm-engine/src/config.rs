//! The world config (`config.json`, the engine's input) and its short forms.
//!
//! Keys, as the lab's engine reads them: `task` (the world's name), `seed`, `agents` (a list, or a
//! number N meaning `agent-1 .. agent-N`), `teams` (`{team: [agents]}`, `"KxN"` or `"all"`),
//! `params`, `budget` (`actions`, `perSecond`, `burst`), `channels` (`topology`, `public`,
//! `messageBudget`, `maxChars`, `inbox`), `durationS`, `standingsEveryS`, `stubMoves`, and
//! `policies` (`{agent: policy}` for the stub move, default `greedy`).

use serde_json::{Map, Value};

use crate::EngineError;

/// A config with its short forms written out, as the lab's `expand()` does: `"agents": 200` becomes
/// `["agent-1", ..., "agent-200"]`; `"teams": "20x10"` becomes 20 teams of 10 in agent order
/// (`team-1` first); `"teams": "all"` becomes one team, `team-1`, of every agent. A config that
/// already lists them is returned as it is.
pub fn expand(config: &Value) -> Result<Map<String, Value>, EngineError> {
    let mut c = match config {
        Value::Object(m) => m.clone(),
        _ => return Err(EngineError::Config("the config must be a JSON object".into())),
    };
    if let Some(Value::Number(n)) = c.get("agents") {
        let n = n
            .as_u64()
            .ok_or_else(|| EngineError::Config("agents must be a whole number or a list".into()))?;
        let list: Vec<Value> = (1..=n).map(|i| Value::String(format!("agent-{i}"))).collect();
        c.insert("agents".into(), Value::Array(list));
    }
    let agents: Vec<Value> = match c.get("agents") {
        Some(Value::Array(a)) => a.clone(),
        _ => {
            return Err(EngineError::Config("agents must be a whole number or a list of ids".into()))
        }
    };
    match c.get("teams") {
        Some(Value::String(s)) if s == "all" => {
            let mut t = Map::new();
            t.insert("team-1".into(), Value::Array(agents));
            c.insert("teams".into(), Value::Object(t));
        }
        Some(Value::String(s)) => {
            let lower = s.to_lowercase();
            let parts: Vec<&str> = lower.split('x').collect();
            let parse = |p: &str| p.trim().parse::<usize>().ok();
            let (k, size) = match parts.as_slice() {
                [a, b] => match (parse(a), parse(b)) {
                    (Some(k), Some(size)) => (k, size),
                    _ => return Err(EngineError::Config(format!("teams {s} is not KxN"))),
                },
                _ => return Err(EngineError::Config(format!("teams {s} is not KxN"))),
            };
            if k.checked_mul(size) != Some(agents.len()) {
                return Err(EngineError::Config(format!(
                    "teams {s} do not cover {} agents",
                    agents.len()
                )));
            }
            let mut t = Map::new();
            for i in 0..k {
                t.insert(
                    format!("team-{}", i + 1),
                    Value::Array(agents[i * size..(i + 1) * size].to_vec()),
                );
            }
            c.insert("teams".into(), Value::Object(t));
        }
        _ => {}
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn short_forms_expand_as_the_lab_does() {
        let c = expand(&json!({"agents": 4, "teams": "2x2"})).unwrap();
        assert_eq!(c["agents"], json!(["agent-1", "agent-2", "agent-3", "agent-4"]));
        assert_eq!(
            c["teams"],
            json!({"team-1": ["agent-1", "agent-2"], "team-2": ["agent-3", "agent-4"]})
        );
        let keys: Vec<&String> = c["teams"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["team-1", "team-2"]);

        let c = expand(&json!({"agents": 3, "teams": "all"})).unwrap();
        assert_eq!(c["teams"], json!({"team-1": ["agent-1", "agent-2", "agent-3"]}));

        let c = expand(&json!({"agents": 2, "teams": "1X2"})).unwrap();
        assert_eq!(c["teams"], json!({"team-1": ["agent-1", "agent-2"]}));

        let given = json!({"agents": ["a", "b"], "teams": {"x": ["b"], "y": ["a"]}});
        assert_eq!(Value::Object(expand(&given).unwrap()), given);
    }

    #[test]
    fn teams_that_do_not_cover_the_agents_are_refused() {
        let err = expand(&json!({"agents": 5, "teams": "2x2"})).unwrap_err();
        assert_eq!(err, EngineError::Config("teams 2x2 do not cover 5 agents".into()));
        assert!(expand(&json!({"agents": 4, "teams": "2y2"})).is_err());
        assert!(expand(&json!({"agents": "four"})).is_err());
    }
}
