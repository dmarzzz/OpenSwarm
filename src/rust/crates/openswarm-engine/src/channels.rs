//! Who may write to whom: a port of the lab's `tasks/channels.py`. The engine hosts every message;
//! a topology is a rule the engine enforces on `say`.
//!
//! - `none`: nobody may write
//! - `team`: every member may write to its team channel and to any teammate
//! - `ring`: a member may write only to its two neighbours in the team (the team list is the ring
//!   order)
//! - `hub`: a member may write only to the team's first member (the hub); the hub may write to any
//!   teammate
//! - `liaison`: as `team`, and each team's first member (the liaison) may also write to the other
//!   liaisons
//! - `all`: team channel, and a direct message to any agent
//!
//! `public: true` adds one channel that everyone reads, to any topology.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::{
    py::{py_int, take_chars, truthy},
    EngineError,
};

/// The topologies a game may declare.
pub const TOPOLOGIES: &[&str] = &["none", "team", "ring", "hub", "liaison", "all"];
/// Messages per second per agent (one every two seconds), fixed by the engine.
pub const SAY_PER_SECOND: f64 = 0.5;
/// Messages an agent may send at once.
pub const SAY_BURST: f64 = 3.0;

/// Another agent's words as a recipient may see them: one short line of plain characters (`A-Z a-z
/// 0-9` and `` .,:;!?'()+=/#_-``). Control sequences, line breaks, quotes, brackets and anything
/// else become spaces; runs of spaces collapse; at most `max_chars` characters.
pub fn sanitise(text: &str, max_chars: usize) -> String {
    let plain: String = text
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || " .,:;!?'()+=/#_-".contains(c) { c } else { ' ' })
        .collect();
    let joined = plain.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    take_chars(&joined, max_chars)
}

/// The channels of one game: topology, public channel, budgets, and the team layout they route
/// over.
#[derive(Debug, Clone)]
pub struct Channels {
    /// One of [`TOPOLOGIES`].
    pub topology: String,
    /// Whether the public channel exists.
    pub public: bool,
    /// Messages each agent may send in the game.
    pub budget: i64,
    /// Longest message, in characters, after sanitising.
    pub max_chars: usize,
    /// Messages kept per recipient (`inbox`); `None` keeps every one.
    pub keep: Option<usize>,
    /// Message rate per second.
    pub rate: f64,
    /// Message burst.
    pub burst: f64,
    /// Whether `say` is available at all.
    pub on: bool,
    agents: Vec<String>,
    agent_set: BTreeSet<String>,
    teams: Vec<(String, Vec<String>)>,
    team_of: BTreeMap<String, String>,
}

impl Channels {
    /// Channels from the config's `channels` object (absent means `none`), the agents and the teams
    /// in config order.
    pub fn new(
        cfg: Option<&Value>,
        agents: &[String],
        teams: &[(String, Vec<String>)],
    ) -> Result<Self, EngineError> {
        let empty = Map::new();
        let cfg = cfg.and_then(Value::as_object).unwrap_or(&empty);
        let topology = match cfg.get("topology") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            v if !truthy(v) => "none".to_string(),
            Some(other) => return Err(EngineError::Config(format!("unknown topology {other}"))),
            None => "none".to_string(),
        };
        if !TOPOLOGIES.contains(&topology.as_str()) {
            return Err(EngineError::Config(format!("unknown topology '{topology}'")));
        }
        let int_of = |k: &str, d: i64| -> Result<i64, EngineError> {
            match cfg.get(k) {
                None => Ok(d),
                Some(v) => py_int(v).ok_or_else(|| {
                    EngineError::Config(format!("channels.{k} must be a whole number"))
                }),
            }
        };
        let budget = int_of("messageBudget", 20)?;
        let max_chars = int_of("maxChars", 200)?.max(0) as usize;
        let keep = match cfg.get("inbox") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                py_int(v)
                    .ok_or_else(|| {
                        EngineError::Config("channels.inbox must be a whole number".into())
                    })?
                    .max(0) as usize,
            ),
        };
        let public = truthy(cfg.get("public"));
        let mut team_of = BTreeMap::new();
        for (t, members) in teams {
            for a in members {
                team_of.insert(a.clone(), t.clone());
            }
        }
        Ok(Channels {
            on: topology != "none" || public,
            topology,
            public,
            budget,
            max_chars,
            keep,
            rate: SAY_PER_SECOND,
            burst: SAY_BURST,
            agents: agents.to_vec(),
            agent_set: agents.iter().cloned().collect(),
            teams: teams.to_vec(),
            team_of,
        })
    }

    /// The message terms of this game, as the rules state them.
    pub fn terms(&self) -> Value {
        json!({"topology": self.topology, "public": self.public, "messageBudget": self.budget, "maxChars": self.max_chars,
               "messagesPerSecond": self.rate, "messageBurst": self.burst as i64,
               "inbox": self.keep.map_or(json!("all"), |k| json!(k))})
    }

    fn team(&self, agent: &str) -> &[String] {
        self.team_of
            .get(agent)
            .and_then(|t| self.teams.iter().find(|(id, _)| id == t))
            .map_or(&[][..], |(_, m)| m.as_slice())
    }

    /// What this agent may do, in words it can act on.
    pub fn describe(&self, agent: &str) -> Vec<String> {
        let team = self.team(agent);
        let t = self.topology.as_str();
        let mut out = Vec::new();
        if self.public {
            out.push("\"public\" reaches everyone".to_string());
        }
        if matches!(t, "team" | "liaison" | "all") && !team.is_empty() {
            out.push("\"team\" reaches your whole team".to_string());
        }
        if matches!(t, "team" | "liaison") && !team.is_empty() {
            out.push("a teammate id reaches that teammate".to_string());
        }
        if t == "ring" && team.len() > 1 {
            out.push(format!(
                "you may write only to your neighbours {}",
                self.neighbours(agent).join(" and ")
            ));
        }
        if t == "hub" && !team.is_empty() {
            out.push(if team[0] == agent {
                "you are the hub: you may write to any teammate".to_string()
            } else {
                format!("you may write only to your hub {}", team[0])
            });
        }
        if t == "liaison" && !team.is_empty() && team[0] == agent {
            let l = self.liaisons(Some(agent));
            out.push(format!(
                "you are your team's liaison: you may also write to the other liaisons {}",
                l[..l.len().min(8)].join(", ")
            ));
        }
        if t == "all" {
            out.push("any agent id reaches that agent".to_string());
        }
        out
    }

    /// Values of `to` this agent may use, for a program (at most 16; `all` lists the channels and
    /// teammates only).
    pub fn targets(&self, agent: &str) -> Vec<String> {
        let team = self.team(agent);
        let t = self.topology.as_str();
        let mut out = Vec::new();
        if self.public {
            out.push("public".to_string());
        }
        if matches!(t, "team" | "liaison" | "all") && !team.is_empty() {
            out.push("team".to_string());
        }
        if matches!(t, "team" | "liaison" | "all") {
            out.extend(team.iter().filter(|a| *a != agent).cloned());
        }
        if t == "ring" {
            out.extend(self.neighbours(agent));
        }
        if t == "hub" && !team.is_empty() {
            if team[0] == agent {
                out.extend(team.iter().filter(|a| *a != agent).cloned());
            } else {
                out.push(team[0].clone());
            }
        }
        if t == "liaison" && !team.is_empty() && team[0] == agent {
            out.extend(self.liaisons(Some(agent)));
        }
        out.truncate(16);
        out
    }

    /// The agent's two ring neighbours in its team, sorted (none in a team of fewer than two).
    pub fn neighbours(&self, agent: &str) -> Vec<String> {
        let team = self.team(agent);
        if team.len() < 2 {
            return Vec::new();
        }
        let Some(i) = team.iter().position(|a| a == agent) else { return Vec::new() };
        let n = team.len();
        let set: BTreeSet<&String> =
            [&team[(i + n - 1) % n], &team[(i + 1) % n]].into_iter().collect();
        set.into_iter().filter(|a| *a != agent).cloned().collect()
    }

    /// Every team's first member (by team id), but `agent`.
    pub fn liaisons(&self, agent: Option<&str>) -> Vec<String> {
        let mut teams: Vec<&(String, Vec<String>)> = self.teams.iter().collect();
        teams.sort_by(|a, b| a.0.cmp(&b.0));
        teams
            .into_iter()
            .filter_map(|(_, m)| m.first())
            .filter(|f| Some(f.as_str()) != agent)
            .cloned()
            .collect()
    }

    /// Where a message from `sender` to `to` goes: `Ok((channel name, recipients))` or
    /// `Err(reason)`.
    pub fn route(&self, sender: &str, to: &str) -> Result<(String, Vec<String>), String> {
        let team_id = self.team_of.get(sender);
        let team = self.team(sender);
        let t = self.topology.as_str();
        if to == "public" {
            if !self.public {
                return Err("there is no public channel in this game".into());
            }
            return Ok((
                "public".into(),
                self.agents.iter().filter(|a| *a != sender).cloned().collect(),
            ));
        }
        if to == "team" {
            let Some(team_id) =
                team_id.filter(|_| matches!(t, "team" | "liaison" | "all") && !team.is_empty())
            else {
                return Err("you have no team channel in this game".into());
            };
            return Ok((
                format!("team:{team_id}"),
                team.iter().filter(|a| *a != sender).cloned().collect(),
            ));
        }
        if !self.agent_set.contains(to) || to == sender {
            return Err("unknown recipient".into());
        }
        let same = team.iter().any(|a| a == to);
        let ok = t == "all" ||
            (matches!(t, "team" | "liaison") && same) ||
            (t == "ring" && self.neighbours(sender).iter().any(|a| a == to)) ||
            (t == "hub" && same && (team[0] == sender || team[0] == to)) ||
            (t == "liaison" &&
                !team.is_empty() &&
                team[0] == sender &&
                self.liaisons(Some(sender)).iter().any(|a| a == to));
        if !ok {
            return Err(format!("you may not write to {to} in this game"));
        }
        Ok(("dm".into(), vec![to.to_string()]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> (Vec<String>, Vec<(String, Vec<String>)>) {
        let agents: Vec<String> = (1..=6).map(|i| format!("a{i}")).collect();
        let teams = vec![
            ("t1".to_string(), agents[0..3].to_vec()),
            ("t2".to_string(), agents[3..6].to_vec()),
        ];
        (agents, teams)
    }

    fn ch(topology: &str, public: bool) -> Channels {
        let (agents, teams) = layout();
        Channels::new(Some(&json!({"topology": topology, "public": public})), &agents, &teams)
            .unwrap()
    }

    fn to(c: &Channels, from: &str, to: &str) -> Result<(String, Vec<String>), String> {
        c.route(from, to)
    }

    #[test]
    fn sanitise_keeps_one_plain_line() {
        assert_eq!(sanitise("hi\nthere\t<b>\"x\"</b>  ok!", 200), "hi there b x /b ok!");
        assert_eq!(sanitise("\u{1b}[31mred é", 200), "31mred");
        assert_eq!(sanitise("abcdef", 3), "abc");
        assert_eq!(sanitise("   ", 10), "");
    }

    #[test]
    fn none_refuses_everything() {
        let c = ch("none", false);
        assert!(!c.on);
        assert_eq!(to(&c, "a1", "a2").unwrap_err(), "you may not write to a2 in this game");
        assert_eq!(to(&c, "a1", "team").unwrap_err(), "you have no team channel in this game");
        assert_eq!(to(&c, "a1", "public").unwrap_err(), "there is no public channel in this game");
    }

    #[test]
    fn team_reaches_teammates_only() {
        let c = ch("team", false);
        assert_eq!(
            to(&c, "a1", "team").unwrap(),
            ("team:t1".into(), vec!["a2".into(), "a3".into()])
        );
        assert_eq!(to(&c, "a1", "a3").unwrap(), ("dm".into(), vec!["a3".into()]));
        assert_eq!(to(&c, "a1", "a4").unwrap_err(), "you may not write to a4 in this game");
        assert_eq!(to(&c, "a1", "a1").unwrap_err(), "unknown recipient");
        assert_eq!(to(&c, "a1", "zz").unwrap_err(), "unknown recipient");
        assert_eq!(c.targets("a1"), ["team", "a2", "a3"]);
    }

    #[test]
    fn ring_reaches_neighbours_only() {
        let (agents, _) = layout();
        let teams = vec![
            ("t1".to_string(), agents[0..4].to_vec()),
            ("t2".to_string(), agents[4..6].to_vec()),
        ];
        let c = Channels::new(Some(&json!({"topology": "ring"})), &agents, &teams).unwrap();
        assert_eq!(c.neighbours("a1"), ["a2", "a4"]);
        assert!(to(&c, "a1", "a2").is_ok());
        assert!(to(&c, "a1", "a4").is_ok());
        assert_eq!(to(&c, "a1", "a3").unwrap_err(), "you may not write to a3 in this game");
        assert_eq!(to(&c, "a1", "team").unwrap_err(), "you have no team channel in this game");
        assert_eq!(c.neighbours("a5"), ["a6"]);
        assert_eq!(c.describe("a1"), ["you may write only to your neighbours a2 and a4"]);
    }

    #[test]
    fn hub_routes_through_the_first_member() {
        let c = ch("hub", false);
        assert!(to(&c, "a2", "a1").is_ok());
        assert_eq!(to(&c, "a2", "a3").unwrap_err(), "you may not write to a3 in this game");
        assert!(to(&c, "a1", "a3").is_ok());
        assert_eq!(to(&c, "a1", "a4").unwrap_err(), "you may not write to a4 in this game");
        assert_eq!(c.targets("a2"), ["a1"]);
        assert_eq!(c.targets("a1"), ["a2", "a3"]);
    }

    #[test]
    fn liaisons_reach_each_other() {
        let c = ch("liaison", false);
        assert!(to(&c, "a1", "a4").is_ok());
        assert_eq!(to(&c, "a2", "a4").unwrap_err(), "you may not write to a4 in this game");
        assert!(to(&c, "a2", "team").is_ok());
        assert!(to(&c, "a2", "a3").is_ok());
        assert_eq!(c.targets("a1"), ["team", "a2", "a3", "a4"]);
        assert_eq!(c.liaisons(None), ["a1", "a4"]);
    }

    #[test]
    fn all_reaches_anyone_and_public_everyone() {
        let c = ch("all", true);
        assert!(to(&c, "a1", "a6").is_ok());
        let (name, rcpt) = to(&c, "a1", "public").unwrap();
        assert_eq!(name, "public");
        assert_eq!(rcpt, ["a2", "a3", "a4", "a5", "a6"]);
        let p = ch("none", true);
        assert!(p.on);
        assert!(to(&p, "a1", "public").is_ok());
        assert_eq!(to(&p, "a1", "a2").unwrap_err(), "you may not write to a2 in this game");
    }

    #[test]
    fn unknown_topology_is_refused() {
        let (agents, teams) = layout();
        assert!(Channels::new(Some(&json!({"topology": "mesh"})), &agents, &teams).is_err());
    }
}
