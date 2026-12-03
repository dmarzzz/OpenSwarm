//! What `swarm` prints: one compact JSON object and a newline, never more than [`MAX_OUT`] bytes in
//! all.

use serde_json::{json, Value};

/// The most a single command prints (P8: tool output is bounded).
pub const MAX_OUT: usize = 64 * 1024;

/// The whole record printed for `v`: compact JSON and its newline, at most [`MAX_OUT`] bytes.
pub fn record(v: &Value) -> String {
    let mut s = capped(v, MAX_OUT - 1);
    s.push('\n');
    s
}

/// Write `record(v)` to `w` in one call.
pub fn emit(mut w: impl std::io::Write, v: &Value) {
    let _ = w.write_all(record(v).as_bytes());
    let _ = w.flush();
}

/// `v` as compact JSON if it fits in `max` bytes; otherwise a valid JSON object that says so and
/// carries as much of the start as fits.
pub fn capped(v: &Value, max: usize) -> String {
    let s = serde_json::to_string(v).expect("a Value always serialises");
    if s.len() <= max {
        return s;
    }
    let mut keep = max.saturating_sub(128);
    loop {
        let mut cut = keep.min(s.len());
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        let out = json!({"truncated": true, "bytes": s.len(), "head": &s[..cut]}).to_string();
        if out.len() <= max || cut == 0 {
            return out;
        }
        // Escaping grew it past the cap: drop the overshoot and try again.
        keep = cut.saturating_sub(out.len() - max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_output_is_untouched() {
        assert_eq!(capped(&json!({"b": 1, "a": [1, 2]}), MAX_OUT), r#"{"b":1,"a":[1,2]}"#);
    }

    #[test]
    fn large_output_is_valid_json_within_the_cap() {
        for filler in ["x", "\"", "é", "\n"] {
            let v = json!({"board": filler.repeat(100_000)});
            let s = capped(&v, MAX_OUT);
            assert!(s.len() <= MAX_OUT, "{filler:?}: {}", s.len());
            let back: Value = serde_json::from_str(&s).unwrap();
            assert_eq!(back["truncated"], true);
            assert_eq!(back["bytes"], serde_json::to_string(&v).unwrap().len());
            assert!(back["head"].as_str().unwrap().starts_with("{\"board\":\""));
        }
    }

    #[test]
    fn the_emitted_stream_with_its_newline_fits_the_cap() {
        for filler in ["x", "\"", "é"] {
            for len in [MAX_OUT - 20, MAX_OUT - 12, MAX_OUT - 11, MAX_OUT, 100_000] {
                let v = json!({"b": filler.repeat(len / filler.len())});
                let mut stream = Vec::new();
                emit(&mut stream, &v);
                assert!(stream.len() <= MAX_OUT, "{filler:?} {len}: {}", stream.len());
                assert_eq!(stream.last(), Some(&b'\n'));
                assert_eq!(stream.iter().filter(|&&b| b == b'\n').count(), 1);
                serde_json::from_slice::<Value>(&stream).unwrap();
            }
        }
    }
}
