//! Pure validation shared by planning, registration and launch. No world code is loaded here.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::spec::SwarmSpec;

pub(crate) fn check(s: &SwarmSpec) -> Result<(), String> {
    identifier("name", &s.name, 48)?;
    archive(s)?;
    text("world.name", &s.world.name, 4096)?;
    finite("world.duration_s", s.world.duration_s, 0.001, 86_400.0)?;
    finite("world.standings_every_s", s.world.standings_every_s, 0.001, 86_400.0)?;
    integer("world.state_every", s.world.state_every, 1, 1_000_000)?;
    integer(
        "world.state_max_bytes",
        s.world.state_max_bytes,
        1024,
        crate::spec::DEFAULT_STATE_MAX_BYTES,
    )?;
    if let Some(seed) = &s.world.seed {
        match seed {
            Value::Number(n) if n.is_i64() || n.is_u64() => {}
            Value::String(v) => text("world.seed", v, 4096)?,
            _ => return Err("world.seed must be an integer or nonempty string".into()),
        }
    }
    integer("agents.episodes", u64::from(s.agents.episodes), 1, 1000)?;
    integer("agents.episode_timeout_s", s.agents.episode_timeout_s, 1, 86_400)?;
    let (cpu_max, memory_min, memory_max) = match s.sandbox.kind.as_str() {
        "firecracker" => (32, 128, 8192),
        "apple" | "docker" => (64, 1, 1 << 20),
        _ => (256, 1, 1 << 20),
    };
    integer("sandbox.cpus", u64::from(s.sandbox.cpus), 1, cpu_max)?;
    integer("sandbox.memory_mib", u64::from(s.sandbox.memory_mib), memory_min, memory_max)?;
    integer("sandbox.start_parallel", u64::from(s.sandbox.start_parallel), 1, 64)?;
    for (key, value) in [("sandbox.image", &s.sandbox.image), ("sandbox.reason", &s.sandbox.reason)]
    {
        if let Some(v) = value {
            text(key, v, 4096)?;
        }
    }
    if let Some(v) = &s.agents.model {
        model_name("agents.model", v)?;
    }
    for (key, value) in
        [("agents.policy", &s.agents.policy), ("agents.command_row", &s.agents.command_row)]
    {
        if let Some(v) = value {
            plain_name(key, v)?;
        }
    }
    client(&s.agents.client)?;
    for o in &s.agents.overrides {
        if o.from < 1 || o.to < o.from || o.to > s.agents.count {
            return Err(format!(
                "agents.overrides: from = {}, to = {} is not a range within 1..={}",
                o.from, o.to, s.agents.count
            ));
        }
        if let Some(v) = &o.client {
            client(v)?;
        }
        if let Some(v) = &o.model {
            model_name("agents.overrides.model", v)?;
        }
        if let Some(v) = &o.policy {
            plain_name("agents.overrides.policy", v)?;
        }
    }
    if let Some(command) = &s.agents.command {
        if command.is_empty() || command.len() > 128 {
            return Err("agents.command must contain 1..=128 argv elements".into());
        }
        if command[0].is_empty() {
            return Err("agents.command executable must be nonempty".into());
        }
        for arg in command {
            if arg.len() > 8192 || arg.contains('\0') {
                return Err(
                    "agents.command arguments must be at most 8192 bytes and contain no NUL".into(),
                );
            }
        }
        let encoded = serde_json::to_vec(command).map_err(|e| format!("agents.command: {e}"))?;
        if encoded.len() > crate::spec::MAX_SETTING_BYTES {
            return Err("agents.command JSON encoding exceeds the 16 KiB guest setting limit".into());
        }
    }
    let mut command_used = false;
    let mut settings_bytes = 0usize;
    for i in 1..=s.agents.count {
        let mut c = &s.agents.client;
        let mut model = s.agents.model.as_deref();
        for o in s.agents.overrides.iter().filter(|o| (o.from..=o.to).contains(&i)) {
            if let Some(v) = &o.client {
                c = v;
            }
            if let Some(v) = &o.model {
                model = Some(v);
            }
        }
        if c == "command" {
            command_used = true;
            if s.agents.command.is_none() {
                return Err("agents.command is required for client = command".into());
            }
            if s.sandbox.kind != "process" && s.agents.command_row.is_none() {
                return Err("agents.command_row is required for a guest command client".into());
            }
        }
        if c != "scripted" && s.gateway.mode.is_none() {
            return Err("gateway.mode is required for agents with a model client".into());
        }
        if c == "nanocodex" && model.is_none() {
            return Err(format!("agents.model is required for nanocodex (agent-{i})"));
        }
        settings_bytes += 1024 +
            model.map_or(0, str::len) +
            if c == "command" {
                s.agents.command.as_ref().map_or(0, |args| args.iter().map(|v| v.len() + 4).sum())
            } else {
                0
            };
        if settings_bytes > 4 * 1024 * 1024 {
            return Err("agents settings exceed the 4 MiB resolved-plan budget; reduce command size or agent count".into());
        }
        if let Some(m) = model &&
            c != "scripted" &&
            !s.gateway.models.is_empty() &&
            !s.gateway.models.iter().any(|v| v == m)
        {
            return Err(format!(
                "agents.model {m:?} for agent-{i} is not allowed by gateway.models"
            ));
        }
    }
    if !command_used && (s.agents.command.is_some() || s.agents.command_row.is_some()) {
        return Err(
            "agents.command/command_row were supplied but no agent uses client = command".into()
        );
    }
    if s.sandbox.kind == "process" && s.agents.command_row.is_some() {
        return Err("agents.command_row is unsupported for process rehearsal; it selects a guest image launch row".into());
    }
    teams(s.world.teams.as_ref(), s.agents.count)?;
    for (key, value) in &s.world.budget {
        match key.as_str() {
            "actions" => whole_value(&format!("world.budget.{key}"), value, 0, 1_000_000_000)?,
            "perSecond" | "burst" => {
                number_value(&format!("world.budget.{key}"), value, 0.0, 1_000_000.0)?
            }
            _ => {
                return Err(format!(
                    "unknown world.budget.{key}; expected actions, perSecond or burst"
                ))
            }
        }
    }
    for (key, value) in &s.world.channels {
        let field = format!("world.channels.{key}");
        match key.as_str() {
            "topology"
                if value.as_str().is_some_and(|v| {
                    ["none", "team", "ring", "hub", "liaison", "all"].contains(&v)
                }) => {}
            "topology" => {
                return Err(format!("{field} must be none, team, ring, hub, liaison or all"))
            }
            "public" if value.is_boolean() => {}
            "public" => return Err(format!("{field} must be boolean")),
            "messageBudget" | "inbox" => whole_value(&field, value, 0, 1_000_000)?,
            "maxChars" => whole_value(&field, value, 0, 65_536)?,
            _ => {
                return Err(format!(
                    "unknown {field}; expected topology, public, messageBudget, maxChars or inbox"
                ))
            }
        }
    }
    if let Some(v) = s.limits.edge_rps {
        finite("limits.edge_rps", v, f64::MIN_POSITIVE, 1_000_000.0)?;
    }
    for (key, value, max) in [
        ("limits.edge_burst", s.limits.edge_burst.map(u64::from), 1_000_000),
        ("limits.pids", s.limits.pids.map(u64::from), 65_536),
        ("limits.max_body_bytes", s.limits.max_body_bytes.map(|v| v as u64), 4 << 20),
        ("limits.tool_output_bytes", s.limits.tool_output_bytes.map(|v| v as u64), 4 << 20),
        ("gateway.rpm", s.gateway.rpm.map(u64::from), u64::from(u32::MAX)),
        ("gateway.tpm", s.gateway.tpm, i64::MAX as u64),
        ("gateway.max_output_tokens", s.gateway.max_output_tokens, i64::MAX as u64),
    ] {
        if let Some(v) = value {
            integer(key, v, 1, max)?;
        }
    }
    if let Some(mode) = s.gateway.mode.as_deref() {
        if !["mock", "openai", "anthropic", "upstream"].contains(&mode) {
            return Err("gateway.mode must be mock, openai, anthropic or upstream".into());
        }
        if mode == "upstream" && s.gateway.upstream.is_none() {
            return Err("gateway.upstream is required for mode = upstream".into());
        }
        if mode == "mock" && (s.gateway.key_file.is_some() || s.gateway.upstream.is_some()) {
            return Err(
                "gateway mock mode does not use key_file or upstream; remove those settings".into(),
            );
        }
    }
    for (key, value) in
        [("gateway.key_file", &s.gateway.key_file), ("gateway.upstream", &s.gateway.upstream)]
    {
        if let Some(v) = value {
            text(key, v, 4096)?;
        }
    }
    let mut models = BTreeSet::new();
    for model in &s.gateway.models {
        text("gateway.models", model, 4096)?;
        if !models.insert(model) {
            return Err(format!("gateway.models contains duplicate {model:?}"));
        }
    }
    Ok(())
}

fn client(value: &str) -> Result<(), String> {
    if ["scripted", "nanocodex", "command"].contains(&value) {
        Ok(())
    } else {
        Err(format!("agents.client {value:?} is not built in; use scripted, nanocodex or command (codex, claude and pi use command recipes)"))
    }
}

fn plain_name(field: &str, value: &str) -> Result<(), String> {
    if crate::spec::valid_guest_name(value) {
        Ok(())
    } else {
        Err(format!("{field} must be 1..=32 ASCII letters, digits, '_' or '-'"))
    }
}

fn model_name(field: &str, value: &str) -> Result<(), String> {
    if crate::spec::valid_model_name(value) {
        Ok(())
    } else {
        Err(format!("{field} must be 1..=128 printable ASCII bytes without spaces"))
    }
}

fn text(field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.trim().is_empty() || value.len() > max || value.chars().any(char::is_control) {
        Err(format!(
            "{field} must be nonempty, at most {max} bytes and contain no control characters"
        ))
    } else {
        Ok(())
    }
}

fn identifier(field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.is_empty() ||
        value.len() > max ||
        value.starts_with('.') ||
        !value.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        Err(format!("{field} must be 1..={max} of [A-Za-z0-9._-], not starting with '.'"))
    } else {
        Ok(())
    }
}

fn finite(field: &str, value: f64, min: f64, max: f64) -> Result<(), String> {
    if !value.is_finite() || value < min || value > max {
        Err(format!("{field} must be finite and in {min}..={max}"))
    } else {
        Ok(())
    }
}

fn integer(field: &str, value: u64, min: u64, max: u64) -> Result<(), String> {
    if value < min || value > max {
        Err(format!("{field} must be {min}..={max}"))
    } else {
        Ok(())
    }
}

fn whole_value(field: &str, value: &Value, min: u64, max: u64) -> Result<(), String> {
    integer(field, value.as_u64().ok_or_else(|| format!("{field} must be an integer"))?, min, max)
}

fn number_value(field: &str, value: &Value, min: f64, max: f64) -> Result<(), String> {
    finite(field, value.as_f64().ok_or_else(|| format!("{field} must be a number"))?, min, max)
}

fn teams(value: Option<&Value>, count: u32) -> Result<(), String> {
    match value {
        None => Ok(()),
        Some(Value::String(s)) if s == "all" => Ok(()),
        Some(Value::String(s)) => {
            let parts: Vec<_> = s.split(['x', 'X']).collect();
            let valid = match parts.as_slice() {
                [k, n] => k
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .zip(n.trim().parse::<u32>().ok())
                    .is_some_and(|(k, n)| k > 0 && n > 0 && k.checked_mul(n) == Some(count)),
                _ => false,
            };
            if valid {
                Ok(())
            } else {
                Err(format!("world.teams must be KxN covering all {count} agents, or all"))
            }
        }
        Some(Value::Object(map)) => {
            let allowed: BTreeSet<_> = (1..=count).map(|i| format!("agent-{i}")).collect();
            let mut seen = BTreeSet::new();
            for (team, members) in map {
                identifier("world.teams team name", team, 64)?;
                let members = members.as_array().filter(|v| !v.is_empty()).ok_or_else(|| {
                    "world.teams members must be a nonempty list of agent ids".to_string()
                })?;
                for member in members {
                    let m = member
                        .as_str()
                        .filter(|m| allowed.contains(*m))
                        .ok_or_else(|| format!("world.teams contains unknown agent {member}"))?;
                    if !seen.insert(m.to_string()) {
                        return Err(format!("world.teams contains duplicate agent {m}"));
                    }
                }
            }
            if seen != allowed {
                return Err(format!("world.teams must cover all {count} agents exactly once"));
            }
            Ok(())
        }
        _ => Err("world.teams must be KxN, all, or a table of agent-id lists".into()),
    }
}

/// `[archive]` (ARCHIVE_CONTRACT.md §3): enabled needs an `http(s)://` `url` with no credential in
/// it; `token_env` names an environment variable (`[A-Za-z_][A-Za-z0-9_]*`), so a token can never
/// be written into the spec by mistake.
fn archive(s: &SwarmSpec) -> Result<(), String> {
    let a = &s.archive;
    let env_ok = !a.token_env.is_empty() &&
        a.token_env.len() <= 128 &&
        !a.token_env.starts_with(|c: char| c.is_ascii_digit()) &&
        a.token_env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !env_ok {
        return Err(
            "archive.token_env must name an environment variable ([A-Za-z_][A-Za-z0-9_]*)".into()
        );
    }
    if let Some(url) = &a.url {
        text("archive.url", url, 2048)?;
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .ok_or("archive.url must start with https:// or http://")?;
        if rest.is_empty() || rest.contains('@') || url.ends_with('/') {
            return Err(
                "archive.url must be a host and path with no credential and no trailing slash"
                    .into(),
            );
        }
    } else if a.enabled {
        return Err("archive.url is required when archive.enabled is true".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec() -> SwarmSpec {
        SwarmSpec::from_toml("name = 'validation'\n[world]\nname = 'commons'\n[agents]\ncount = 3\nclient = 'scripted'\n[sandbox]\nkind = 'process'\nreason = 'trusted test'\n").unwrap()
    }

    #[test]
    fn budget_and_channel_values_have_closed_typed_contracts() {
        for (field, value) in [
            ("actions", json!(true)),
            ("perSecond", json!(-1)),
            ("burst", json!("3")),
            ("actionz", json!(3)),
        ] {
            let mut s = spec();
            s.world.budget.insert(field.into(), value);
            assert!(s.check().unwrap_err().contains(&format!("world.budget.{field}")));
        }
        for (field, value) in [
            ("topology", json!("secret")),
            ("public", json!(1)),
            ("maxChars", json!(-1)),
            ("inbox", json!(1.5)),
            ("messageBudget", json!(1_000_001)),
        ] {
            let mut s = spec();
            s.world.channels.insert(field.into(), value);
            assert!(s.check().unwrap_err().contains(&format!("world.channels.{field}")));
        }
    }

    #[test]
    fn command_configuration_is_never_silently_unused_and_expansion_is_bounded() {
        let mut s = spec();
        s.agents.command = Some(vec!["python3".into(), "-c".into(), "pass\n".into()]);
        assert!(s.check().unwrap_err().contains("no agent uses"));
        s.agents.client = "command".into();
        s.gateway.mode = Some("mock".into());
        s.check().unwrap();
        s.agents.count = 1000;
        s.agents.command.as_mut().unwrap().push("x".repeat(8192));
        assert!(s.check().unwrap_err().contains("resolved-plan budget"));
    }

    #[test]
    fn team_membership_has_exact_coverage_and_safe_ids() {
        let mut s = spec();
        s.world.teams = Some(json!({"red":["agent-1"],"blue":["agent-2","agent-3"]}));
        s.check().unwrap();
        s.world.teams = Some(json!({"red":["agent-1","agent-2"],"blue":["agent-2","agent-3"]}));
        assert_eq!(s.check().unwrap_err(), "world.teams contains duplicate agent agent-2");
    }
}
