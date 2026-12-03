//! Shared by the collector's integration tests: every streamed event's `src` resolves to a record
//! line (LIVE_API §5.1).

use std::{fs, path::Path};

use openswarm_collector::event::Event;
use serde_json::Value;

/// The field that holds each line-naming `src` key in its file, tried in this order: a world
/// event carries its own `n` and its input's `seq`, and `n` is the one that names its line.
const NUMBERED: [(&str, &str); 3] = [("n", "n"), ("sequence", "seq"), ("seq", "seq")];

/// The record line an event's `src` points at, as `(file, 1-based line)`; panics with the event
/// when it points at nothing.
pub fn resolve(run: &Path, e: &Event) -> (String, u64) {
    let what = || format!("seq {} {} src {:?}", e.seq, e.kind, e.src);
    let file = e.src.get("file").and_then(Value::as_str).unwrap_or_else(|| panic!("{}", what()));
    assert!(!file.starts_with('/') && !file.contains(".."), "a relative file: {}", what());
    let text = fs::read_to_string(run.join(file)).unwrap_or_else(|_| panic!("{}", what()));
    if let Some(line) = e.src.get("line").and_then(Value::as_u64) {
        let l = text.split('\n').nth(line.checked_sub(1).expect("1-based") as usize);
        assert!(l.is_some_and(|l| !l.trim().is_empty()), "no line {line} in {file}: {}", what());
        return (file.to_string(), line);
    }
    for (key, field) in NUMBERED {
        let Some(n) = e.src.get(key).and_then(Value::as_u64) else { continue };
        let found = text.lines().position(|l| {
            serde_json::from_str::<Value>(l).is_ok_and(|v| v[field].as_u64() == Some(n))
        });
        let i = found.unwrap_or_else(|| panic!("{key} {n} names no line of {file}: {}", what()));
        return (file.to_string(), i as u64 + 1);
    }
    panic!("no line and no number: {}", what());
}
