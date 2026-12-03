//! JSON written exactly as the lab's Python writes it: `json.dumps(v, sort_keys=True,
//! separators=(',', ':'))`.
//!
//! Recorded games from the lab's Python engine are compared with ours byte for byte (SPEC §3.5), so
//! numbers and strings must come out the same: floats in Python's `repr` form (`1.0`, `1e+16`,
//! `1e-05`), integers as integers, and every character outside printable ASCII escaped as `\uXXXX`
//! (Python's default `ensure_ascii`).

use serde_json::{Number, Value};

/// A float as Python's `repr(float)` writes it: the shortest digits that read back to the same
/// value, in fixed notation when the decimal exponent is in `[-4, 16)` (always with a fractional
/// part, `3.0`), otherwise in scientific notation with a signed exponent of at least two digits
/// (`1e+16`, `1.5e-07`). Non-finite values are written as Python's `json` writes them (`NaN`,
/// `Infinity`, `-Infinity`).
pub fn py_float(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    // Rust's `{:e}` is the shortest round-trip form too: "-1.2345e-5", "1e16", "0e0".
    let sci = format!("{x:e}");
    let (neg, rest) = match sci.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, sci.as_str()),
    };
    let (mantissa, exp) = rest.split_once('e').unwrap_or((rest, "0"));
    let exp: i64 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let n = digits.len() as i64;
    // value = 0.<digits> × 10^decpt
    let decpt = exp + 1;
    let mut out = String::with_capacity(digits.len() + 8);
    if neg {
        out.push('-');
    }
    if decpt <= -4 || decpt > 16 {
        out.push_str(&digits[..1]);
        if n > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let e = decpt - 1;
        out.push('e');
        out.push(if e < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", e.abs()));
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..(-decpt) {
            out.push('0');
        }
        out.push_str(&digits);
    } else if decpt >= n {
        out.push_str(&digits);
        for _ in 0..(decpt - n) {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        let d = decpt as usize;
        out.push_str(&digits[..d]);
        out.push('.');
        out.push_str(&digits[d..]);
    }
    out
}

/// A JSON number as Python writes it: integers as integers, floats through [`py_float`].
pub fn py_number(n: &Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        py_float(n.as_f64().unwrap_or(f64::NAN))
    }
}

/// Append a JSON string literal as Python's `json` writes it with `ensure_ascii=True`.
pub fn write_py_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// Append `v` as `json.dumps(v, sort_keys=True, separators=(',', ':'))` writes it.
pub fn write_py_json(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&py_number(n)),
        Value::String(s) => write_py_str(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_py_json(out, x);
            }
            out.push(']');
        }
        Value::Object(m) => {
            // Python sorts str keys by code point; UTF-8 byte order is the same order.
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_py_str(out, k);
                out.push(':');
                write_py_json(out, &m[k]);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_match_python_repr() {
        // Each pair: the value and Python 3's repr of it (also what json.dumps writes).
        let cases: &[(f64, &str)] = &[
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (0.5, "0.5"),
            (0.1, "0.1"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (123456789012345678.0, "1.2345678901234568e+17"),
            (1e-4, "0.0001"),
            (1e-5, "1e-05"),
            (1.5e-7, "1.5e-07"),
            (2.5, "2.5"),
            (1.0 / 3.0, "0.3333333333333333"),
            (2.0 / 3.0, "0.6666666666666666"),
            (100.0, "100.0"),
            (1e22, "1e+22"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (5e-324, "5e-324"),
            (-1234.5678, "-1234.5678"),
            (0.001, "0.001"),
            (12345.678, "12345.678"),
            (9999999999999998.0, "9999999999999998.0"),
            (1e-310, "1e-310"),
            (8.0, "8.0"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ];
        for (x, want) in cases {
            assert_eq!(py_float(*x), *want, "py_float({x:e})");
        }
    }

    #[test]
    fn strings_and_keys_match_python_json() {
        let v: Value =
            serde_json::from_str(r#"{"b":"é\u007f\u0001\"\\\n😀","a":[1,2.0]}"#).unwrap();
        let mut s = String::new();
        write_py_json(&mut s, &v);
        assert_eq!(s, r#"{"a":[1,2.0],"b":"\u00e9\u007f\u0001\"\\\n\ud83d\ude00"}"#);
    }
}
