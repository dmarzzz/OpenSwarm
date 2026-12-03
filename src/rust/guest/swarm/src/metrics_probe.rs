//! Finite model-free observer-interference fixture. Timings are advisory guest output;
//! root episode, edge and Witness records must independently prove every accepted action.
//! Both comparison arms use this same kit and retain the ordinary edge limits.

use crate::{
    cli::Cmd,
    edge::{Edge, Reply},
    out,
};
use serde_json::json;
use std::time::{Duration, Instant};

/// Fixed offered load: ten actions/second for sixty seconds, below the default edge quota.
/// Latency includes a late scheduled wakeup, not just the time after the caller wakes.
const CALLS: u32 = 600;
const INTERVAL: Duration = Duration::from_millis(100);
const DEADLINE: Duration = Duration::from_secs(75);

pub fn run(args: &[String]) -> i32 {
    if !args.is_empty() {
        return 2;
    }
    let Ok(edge) = Edge::from_env() else { return 2 };
    let started = Instant::now();
    let mut observations = Vec::with_capacity(CALLS as usize);
    let mut completed_in_window = 0;
    for ordinal in 0..CALLS {
        let scheduled = started + INTERVAL * ordinal;
        if let Some(wait) = scheduled.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        if started.elapsed() > DEADLINE {
            return 1;
        }
        let response = edge.call(&Cmd::Act(json!({"a": "ping", "x": ordinal})));
        let now = Instant::now();
        if !matches!(response, Reply::Ok(ref value) if value.get("ok") == Some(&json!(true))) {
            return 1;
        }
        if now.duration_since(started) <= INTERVAL * CALLS {
            completed_in_window += 1;
        }
        // Each exchange has its ordinary 15 s transport bound; the fixture also stops
        // at its total deadline. Bounded integer values keep the final record under 64 KiB.
        if now.duration_since(started) > DEADLINE {
            return 1;
        }
        observations.push(now.duration_since(scheduled).as_nanos() as u64);
    }
    let elapsed_ns = started.elapsed().as_nanos() as u64;
    // The normal guest stdout is not exported in full. Carry advisory timings through
    // ordinary world messages only after the measurement window. Native verification
    // rejects overlap between any agent's measured pings and these transport messages.
    // The fixture spec enables public messages, maxChars=1024 and messageBudget=20.
    if let Some(wait) = (started + DEADLINE).checked_duration_since(Instant::now()) {
        std::thread::sleep(wait);
    }
    let messages = timing_messages(&observations, completed_in_window, elapsed_ns);
    for (index, text) in messages.into_iter().enumerate() {
        if index > 0 {
            std::thread::sleep(Duration::from_secs(2));
        }
        if !matches!(edge.call(&Cmd::Say { to: "public".into(), text }),
            Reply::Ok(ref value) if value.get("ok") == Some(&json!(true)))
        {
            return 1;
        }
    }
    edge.note_called();
    out::emit(
        std::io::stdout().lock(),
        &json!({"fixture": "metrics-probe-v1", "calls": CALLS,
            "interval_ns": INTERVAL.as_nanos() as u64,
            "elapsed_ns": elapsed_ns,
            "completed_in_window": completed_in_window,
            "scheduled_response_ns": observations}),
    );
    0
}

fn timing_messages(observations: &[u64], completed: u32, elapsed_ns: u64) -> Vec<String> {
    let mut messages: Vec<String> = observations
        .chunks(64)
        .enumerate()
        .map(|(index, rows)| {
            let values = rows.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
            format!("metrics-probe-v1 data {index} {values}")
        })
        .collect();
    messages.push(format!("metrics-probe-v1 end {CALLS} {completed} {elapsed_ns}"));
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unexpected_arguments_refuse_without_an_edge_call() {
        assert_eq!(run(&["unbounded".into()]), 2);
    }

    #[test]
    fn worst_case_record_fits() {
        let record = json!({"fixture": "metrics-probe-v1", "calls": CALLS,
            "interval_ns": INTERVAL.as_nanos() as u64,
            "elapsed_ns": DEADLINE.as_nanos() as u64,
            "completed_in_window": CALLS,
            "scheduled_response_ns": vec![DEADLINE.as_nanos() as u64; CALLS as usize]});
        let encoded = out::record(&record);
        assert!(encoded.len() < out::MAX_OUT);
        let rows = vec![DEADLINE.as_nanos() as u64; CALLS as usize];
        let messages = timing_messages(&rows, CALLS, DEADLINE.as_nanos() as u64);
        assert_eq!(messages.len(), 11);
        assert!(messages.iter().all(|text| text.len() < 1024));
        let recovered: Vec<u64> = messages[..10]
            .iter()
            .flat_map(|text| {
                text.split_whitespace()
                    .nth(3)
                    .unwrap()
                    .split(',')
                    .map(|x| x.parse::<u64>().unwrap())
            })
            .collect();
        assert_eq!(recovered, rows);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&encoded).unwrap(), record);
    }
}
