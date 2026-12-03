//! `report.md`: what happened in a run, on one page, from the run directory alone (`openswarm
//! report <run>` writes it again at any time). What ran, timings, standings, refusals, messages,
//! raw model usage, edge refusals, probes, replay, survivors.

use std::{collections::BTreeMap, fmt::Write as _, path::Path};

use anyhow::Result;
use openswarm_proto::{Access, Event, Spend};
use serde_json::Value;

use crate::{
    files,
    probes::{ProbeOutcome, ProbeSummary},
};

/// Build the report from the run directory and publish `report.md` durably
/// ([`crate::publish::publish`]). Returns the text.
pub fn write(run: &Path) -> Result<String, crate::RecordError> {
    let text = build(run)
        .map_err(|e| crate::RecordError::Incomplete { what: "report", why: format!("{e:#}") })?;
    crate::publish::publish(&run.join(files::REPORT), text.as_bytes())?;
    Ok(text)
}

fn doc(run: &Path, name: &str) -> Value {
    crate::read_json(&run.join(name)).unwrap_or(Value::Null)
}

fn lines<T: serde::de::DeserializeOwned>(
    run: &Path,
    name: &str,
    notes: &mut Vec<String>,
) -> Vec<T> {
    crate::read_jsonl(&run.join(name)).unwrap_or_else(|e| {
        notes.push(format!("{name}: {e:#}"));
        Vec::new()
    })
}

/// The `q` quantile (nearest rank) of sorted `v`.
fn pct(v: &[u64], q: f64) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    Some(v[((q * v.len() as f64).ceil() as usize).clamp(1, v.len()) - 1])
}

fn short(agent: &str) -> &str {
    agent.rsplit('/').next().unwrap_or(agent)
}

fn cut(s: &str, n: usize) -> String {
    let one: String = s.chars().map(|c| if c == '|' || c.is_control() { ' ' } else { c }).collect();
    if one.chars().count() > n {
        format!("{}…", one.chars().take(n).collect::<String>())
    } else {
        one
    }
}

/// The report text.
pub fn build(run: &Path) -> Result<String> {
    let mut notes = Vec::new();
    let spec: Value = std::fs::read_to_string(run.join(files::SPEC))
        .ok()
        .and_then(|t| openswarm_proto::spec::SwarmSpec::from_toml(&t).ok())
        .and_then(|s| serde_json::to_value(s).ok())
        .unwrap_or(Value::Null);
    let manifest = doc(run, files::MANIFEST);
    let fin = doc(run, files::FINAL);
    let replay = doc(run, files::REPLAY);
    let world = doc(run, files::WORLD);
    let events: Vec<Event> = lines(run, files::EVENTS, &mut notes);
    let spend: Vec<Spend> = lines(run, files::SPEND, &mut notes);
    let access: Vec<Access> = lines(run, files::ACCESS, &mut notes);
    let facts: Vec<Value> = lines(run, files::FACTS, &mut notes);
    let probes: Vec<Value> = lines(run, files::PROBES, &mut notes);
    let timings: Vec<Value> = lines(run, files::TIMINGS, &mut notes);

    let mut o = String::new();
    let id = run.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let _ = writeln!(o, "# Run {id}\n");
    let out = &manifest["outcome"];
    let verdict = if out["ok"] == true { "ok" } else { "FAILED" };
    let _ = write!(o, "**Outcome:** {verdict}");
    if let Some(p) = out["phase"].as_str().filter(|_| out["ok"] != true) {
        let _ = write!(o, " in {p}");
    }
    if let Some(w) = out["why"].as_str() {
        let _ = write!(o, ": {}", cut(w, 300));
    }
    let _ = writeln!(o, "  ");
    let _ = writeln!(
        o,
        "**Closed:** {}  \n**Replay:** {}\n",
        fin["closeReason"].as_str().unwrap_or("not closed (no final.json)"),
        match (replay["match"].as_bool(), replay["error"].as_str()) {
            (Some(true), _) => format!("match ({} events)", replay["events"]),
            (_, Some(e)) => format!("FAILED: {}", cut(e, 200)),
            (Some(false), _) => format!(
                "MISMATCH at {} {}",
                replay["firstMismatch"]["what"].as_str().unwrap_or("?"),
                replay["firstMismatch"]["index"]
            ),
            _ => "not run".into(),
        }
    );

    // --- what ran
    let _ = writeln!(o, "## What ran\n");
    let w = &spec["world"];
    let _ = writeln!(
        o,
        "- world: `{}` seed {} for {} s{}",
        w["name"].as_str().unwrap_or("?"),
        w["seed"],
        w["duration_s"],
        world["via"]
            .as_str()
            .map(|v| format!(" ({v}, source {})", world["source_sha256"].as_str().unwrap_or("?")))
            .unwrap_or_default()
    );
    let a = &spec["agents"];
    let _ = writeln!(
        o,
        "- agents: {} × `{}`{}{}",
        a["count"],
        a["client"].as_str().unwrap_or("?"),
        a["policy"].as_str().map(|p| format!(", policy `{p}`")).unwrap_or_default(),
        a["model"].as_str().map(|m| format!(", model `{m}`")).unwrap_or_default()
    );
    let sb = &manifest["sandbox"];
    let _ = writeln!(
        o,
        "- sandbox: `{}`{}; image `{}` ({} {}); {}",
        spec["sandbox"]["kind"].as_str().unwrap_or("?"),
        spec["sandbox"]["reason"]
            .as_str()
            .map(|r| format!(" (reason: {})", cut(r, 120)))
            .unwrap_or_default(),
        sb["image"]["reference"].as_str().unwrap_or("?"),
        sb["image"]["digest_of"].as_str().unwrap_or("digest"),
        sb["image"]["digest"].as_str().unwrap_or("?"),
        sb["image"]["runtime"].as_str().unwrap_or("?"),
    );
    if let Some(g) = spec["gateway"]["mode"].as_str() {
        let _ = writeln!(o, "- gateway: `{g}`");
    }
    let _ = writeln!(
        o,
        "- versions: openswarm {}, git {}; host processes: {}\n",
        manifest["openswarm"]["version"].as_str().unwrap_or("?"),
        manifest["git"]["commit"].as_str().unwrap_or("?"),
        manifest["hostUsers"].as_str().unwrap_or("?"),
    );

    // --- timings
    let _ = writeln!(o, "## Timings\n");
    let mut ready: Vec<u64> = timings
        .iter()
        .filter(|t| t["source"] == "host" && t["phase"] == "ready")
        .filter_map(|t| t["ms"].as_u64())
        .collect();
    ready.sort_unstable();
    match (pct(&ready, 0.5), ready.last()) {
        (Some(p50), Some(max)) => {
            let _ =
                writeln!(o, "- start → ready: p50 {p50} ms, max {max} ms ({} agents)", ready.len());
        }
        _ => {
            let _ = writeln!(o, "- start → ready: no agent was ready");
        }
    }
    if let Some(g) = fin["gameSeconds"].as_f64() {
        let _ = writeln!(o, "- game length: {g} s");
    }
    if let Some(ms) = manifest["wallMs"].as_u64() {
        let _ = writeln!(o, "- wall clock, spec to record: {:.1} s", ms as f64 / 1000.0);
    }
    let _ = writeln!(o);

    // --- standings
    let _ = writeln!(o, "## Standings\n");
    let scale = fin["scale"].as_f64().unwrap_or(1.0).max(1.0);
    let mut rows: Vec<(i64, String, i64)> = fin["scores"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(a, s)| {
                    (fin["ranks"][a].as_i64().unwrap_or(0), a.clone(), s.as_i64().unwrap_or(0))
                })
                .collect()
        })
        .unwrap_or_default();
    rows.sort();
    let acted =
        rows.iter().filter(|(_, a, _)| fin["actionsUsed"][a].as_i64().unwrap_or(0) > 0).count();
    if rows.is_empty() {
        let _ = writeln!(o, "No final state.\n");
    } else {
        let _ = writeln!(
            o,
            "{} of {} agents acted. Unit: {}.\n",
            acted,
            rows.len(),
            fin["unit"].as_str().unwrap_or("points")
        );
        let _ =
            writeln!(o, "| rank | agent | score | actions | refused |\n|---:|---|---:|---:|---:|");
        for (r, a, s) in rows.iter().take(10) {
            let _ = writeln!(
                o,
                "| {r} | {a} | {} | {} | {} |",
                *s as f64 / scale,
                fin["actionsUsed"][a],
                fin["actionsRefused"][a]
            );
        }
        if rows.len() > 10 {
            let _ = writeln!(o, "\n({} more in final.json)", rows.len() - 10);
        }
        if let Some(ts) = fin["teamScores"].as_object() {
            let mut t: Vec<(i64, &String, i64)> = ts
                .iter()
                .map(|(k, v)| {
                    (fin["teamRanks"][k].as_i64().unwrap_or(0), k, v.as_i64().unwrap_or(0))
                })
                .collect();
            t.sort();
            let _ = writeln!(o, "\n| rank | team | score |\n|---:|---|---:|");
            for (r, k, s) in t {
                let _ = writeln!(o, "| {r} | {k} | {} |", s as f64 / scale);
            }
        }
        let _ = writeln!(o);
    }

    // --- refusals and messages
    let _ = writeln!(o, "## Refusals and messages\n");
    let mut why: BTreeMap<String, u64> = BTreeMap::new();
    for e in events.iter().filter(|e| e.kind == "task.refused") {
        *why.entry(cut(e.reason.as_deref().unwrap_or("?"), 80)).or_default() += 1;
    }
    if why.is_empty() {
        let _ = writeln!(o, "- refusals: none");
    } else {
        let mut v: Vec<_> = why.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let _ = writeln!(o, "- refusals: {}", v.iter().map(|x| x.1).sum::<u64>());
        for (w, n) in v.iter().take(10) {
            let _ = writeln!(o, "  - {n} × {w}");
        }
    }
    let sum = |k: &str| {
        fin[k].as_object().map_or(0, |m| m.values().filter_map(Value::as_i64).sum::<i64>())
    };
    let _ = writeln!(
        o,
        "- messages: {} sent, {} delivered, {} evicted from full inboxes\n",
        sum("messagesSent"),
        sum("messagesDelivered"),
        sum("messagesEvicted")
    );

    // --- model usage
    let _ = writeln!(o, "## Model usage\n");
    if spend.is_empty() {
        let _ = writeln!(o, "No model calls.\n");
    } else {
        let mut by: BTreeMap<&str, (u64, u64, u64)> = BTreeMap::new();
        let mut basis: BTreeMap<&str, u64> = BTreeMap::new();
        for s in &spend {
            let e = by
                .entry(if s.agent.is_empty() { "(no valid tag)" } else { short(&s.agent) })
                .or_default();
            e.0 += 1;
            e.1 += s.input_tokens;
            e.2 += s.output_tokens;
            *basis.entry(s.basis.as_str()).or_default() += 1;
        }
        let _ = writeln!(o, "| agent | calls | tokens in | tokens out |\n|---|---:|---:|---:|");
        for (a, (n, i, out)) in &by {
            let _ = writeln!(o, "| {a} | {n} | {i} | {out} |");
        }
        let basis: Vec<String> = basis.iter().map(|(b, n)| format!("{n} {b}")).collect();
        let _ = writeln!(o, "\nTotal: {} calls (basis: {}).\n", spend.len(), basis.join(", "));
    }

    // --- edge
    let _ = writeln!(o, "## Edge\n");
    let mut limited: BTreeMap<&str, u64> = BTreeMap::new();
    for a in access.iter().filter(|a| a.status == 429) {
        *limited.entry(a.refused.as_deref().unwrap_or("429")).or_default() += 1;
    }
    let n429: u64 = limited.values().sum();
    let _ = writeln!(
        o,
        "- {} requests; {n429} answered 429{}\n",
        access.len(),
        if limited.is_empty() {
            String::new()
        } else {
            format!(
                " ({})",
                limited.iter().map(|(k, v)| format!("{v} {k}")).collect::<Vec<_>>().join(", ")
            )
        }
    );

    // --- probes
    let _ = writeln!(o, "## Probes\n");
    let summary = ProbeSummary::for_run(&probes, &spec);
    let failed: Vec<&Value> =
        probes.iter().filter(|p| ProbeOutcome::of_record(p) == ProbeOutcome::Failed).collect();
    let _ = writeln!(o, "- {summary}");
    for p in failed.iter().take(20) {
        let _ = writeln!(
            o,
            "  - {} `{}`: {}",
            p["agent"].as_str().map(short).unwrap_or("host"),
            p["name"].as_str().unwrap_or("?"),
            cut(p["detail"].as_str().unwrap_or(""), 160)
        );
    }
    let _ = writeln!(o);

    // --- endgame
    let _ = writeln!(o, "## Endgame\n");
    let agents: Vec<String> = spec["agents"]["count"]
        .as_u64()
        .map_or(vec![], |n| (1..=n).map(|i| format!("agent-{i}")).collect());
    let mut survivors: BTreeMap<String, u64> = BTreeMap::new();
    let mut done: BTreeMap<String, u64> = BTreeMap::new();
    for f in &facts {
        let a = f["agent"].as_str().map(short).unwrap_or("?").to_string();
        match f["k"].as_str() {
            Some("survivors") => {
                survivors.insert(a, f["n"].as_u64().unwrap_or(u64::MAX));
            }
            Some("done") => {
                *done.entry(cut(f["why"].as_str().unwrap_or("?"), 100)).or_default() += 1
            }
            _ => {}
        }
    }
    let missing: Vec<&String> = agents.iter().filter(|a| !survivors.contains_key(*a)).collect();
    let _ = writeln!(
        o,
        "- survivors: {} in total{}",
        survivors.values().map(|n| (*n).min(1 << 32)).sum::<u64>(),
        if missing.is_empty() {
            String::new()
        } else {
            format!(
                "; no survivors fact from {}",
                missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            )
        }
    );
    for (w, n) in &done {
        let _ = writeln!(o, "- done: {n} × {w}");
    }
    let stops = manifest["stops"].as_array().map_or(0, Vec::len);
    let stop_errors: Vec<&str> = manifest["stopErrors"]
        .as_array()
        .map_or(vec![], |v| v.iter().filter_map(Value::as_str).collect());
    let _ = writeln!(
        o,
        "- sandboxes stopped with proof: {stops}{}",
        if stop_errors.is_empty() {
            String::new()
        } else {
            format!("; errors: {}", stop_errors.join("; "))
        }
    );
    for n in &notes {
        let _ = writeln!(o, "- unreadable record: {}", cut(n, 200));
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles() {
        assert_eq!(pct(&[], 0.5), None);
        assert_eq!(pct(&[7], 0.5), Some(7));
        assert_eq!(pct(&[1, 2, 3, 4], 0.5), Some(2));
        assert_eq!(pct(&[1, 2, 3, 4, 5], 0.5), Some(3));
        assert_eq!(cut("a|b\nc", 10), "a b c");
        assert_eq!(cut("abcdef", 3), "abc…");
    }
}
