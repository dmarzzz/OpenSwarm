//! Python's text forms of JSON values, as the lab's engine puts them in refusal reasons and event
//! data (`str(x)`, `repr(x)`, `round(x, 1)`, `int(x)`, `float(x)`), so our events read the same
//! byte for byte.

use openswarm_proto::pyjson::py_number;
use serde_json::Value;

/// Python's `str(v)` of a value decoded from JSON: strings as they are, `None`, `True`, `False`,
/// floats in `repr` form, lists and dicts in Python's literal form (`[1, 'a']`, `{'k': None}`).
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python's `repr(v)` of a value decoded from JSON.
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => py_number(n),
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, x)| format!("{}: {}", py_repr_str(k), py_repr(x)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Python's `repr(s)` of a string: single quotes unless the text holds a single quote and no double
/// quote; `\\`, the quote, `\t \n \r` escaped; every other character `str.isprintable()` rejects as
/// `\xNN`, `\uNNNN` or `\UNNNNNNNN` (CPython's `unicode_repr`, with its Unicode table from the
/// private `py_printable` module).
pub fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if !is_printable(c) => {
                let u = c as u32;
                if u < 0x100 {
                    out.push_str(&format!("\\x{u:02x}"));
                } else if u < 0x10000 {
                    out.push_str(&format!("\\u{u:04x}"));
                } else {
                    out.push_str(&format!("\\U{u:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python's `str.isprintable()` of one character: false for the categories Cc, Cf, Cs, Co, Cn, Zl,
/// Zp and Zs, except the ASCII space.
pub fn is_printable(c: char) -> bool {
    let u = c as u32;
    let table = crate::py_printable::NOT_PRINTABLE;
    let i = table.partition_point(|&(_, hi)| hi < u);
    table.get(i).is_none_or(|&(lo, _)| lo > u)
}

/// The first `n` characters of `s` (Python's `s[:n]`, by code point).
pub fn take_chars(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// Python's `round(x, 1)` of a float: correctly rounded from the float's exact value, ties to even.
pub fn round1(x: f64) -> f64 {
    // Rust's fixed-precision formatting is exact and rounds ties to even, as CPython's dtoa does.
    format!("{x:.1}").parse().unwrap_or(x)
}

/// Python's `int(v)` for a config value: an int, a float truncated toward zero, or a decimal
/// string.
pub fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64))
        }
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Python's `float(v)` for a config value: a number or a numeric string.
pub fn py_float_of(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Python's truthiness of a JSON value (`bool(v)`).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// The length of `json.dumps(v, separators=(',', ':'))`: what the lab's size limits measure.
pub fn json_size(v: &Value) -> usize {
    openswarm_proto::canonical(v).len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn str_and_repr_match_python() {
        assert_eq!(py_str(&json!("abc")), "abc");
        assert_eq!(py_str(&json!(null)), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!(3)), "3");
        assert_eq!(py_str(&json!(0.5)), "0.5");
        assert_eq!(py_str(&json!(3.0)), "3.0");
        assert_eq!(py_str(&json!([1, "a", null, [false]])), "[1, 'a', None, [False]]");
        assert_eq!(py_str(&json!({"k": "v", "n": 1.5})), "{'k': 'v', 'n': 1.5}");
        assert_eq!(py_repr_str("it's"), "\"it's\"");
        assert_eq!(py_repr_str("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr_str("x\ny\u{1}"), "'x\\ny\\x01'");
        assert_eq!(take_chars("héllo", 2), "hé");
    }

    #[test]
    fn repr_escapes_what_python_does_not_print() {
        // repr(x) in CPython 3.12 for each string
        for (s, want) in [
            ("\u{a0}", r"'\xa0'"),
            ("d\u{e9}j\u{e0}", "'d\u{e9}j\u{e0}'"),
            ("zero\u{200b}width", r"'zero\u200bwidth'"),
            ("line\u{2028}sep", r"'line\u2028sep'"),
            ("pua\u{e000}", r"'pua\ue000'"),
            ("unassigned\u{378}", r"'unassigned\u0378'"),
            ("tag\u{e0001}", r"'tag\U000e0001'"),
            ("emoji\u{1f600}", "'emoji\u{1f600}'"),
            ("it's\u{7f}", r#""it's\x7f""#),
            ("soft\u{ad}hyphen", r"'soft\xadhyphen'"),
            ("\u{85}\u{3000} \u{feff}", r"'\x85\u3000 \ufeff'"),
            ("\u{10ffff}\u{e01ef}", "'\\U0010ffff\u{e01ef}'"),
        ] {
            assert_eq!(py_repr_str(s), want, "repr of {s:?}");
        }
        assert!(is_printable(' ') && is_printable('~') && is_printable('\u{a1}'));
        assert!(!is_printable('\u{0}') && !is_printable('\u{a0}') && !is_printable('\u{10ffff}'));
    }

    #[test]
    fn round1_matches_python() {
        // round(x, 1) in CPython for each value
        for (x, want) in [
            (0.25, 0.2),
            (0.35, 0.3),
            (0.05, 0.1),
            (0.15, 0.1),
            (2.5, 2.5),
            (0.45, 0.5),
            (599.95, 600.0),
        ] {
            assert_eq!(round1(x), want, "round1({x})");
        }
    }
}
