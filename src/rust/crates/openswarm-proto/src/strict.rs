//! Strict JSON checks on the raw bytes, done before serde sees a frame (`docs/RUST_GUEST.md` §2,
//! §4). serde's `deny_unknown_fields` does not cover extra fields on the unit variants of an
//! internally tagged enum, and its duplicate-key handling is last-wins; both are decided here on
//! the text instead: one top-level object, no duplicate key at any level, bounded nesting, nothing
//! after the value, and a per-kind field allowlist.

use std::fmt;

/// The deepest nesting a frame or fact may have.
pub const MAX_DEPTH: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not well-formed JSON; the byte offset and what was expected.
    Syntax(usize, &'static str),
    NotAnObject,
    Trailing(usize),
    TooDeep,
    Duplicate(String),
    Unknown(String),
    Missing(&'static str),
    NotUtf8,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Syntax(at, what) => write!(f, "bad JSON at byte {at}: expected {what}"),
            Error::NotAnObject => f.write_str("not a JSON object"),
            Error::Trailing(at) => write!(f, "data after the object at byte {at}"),
            Error::TooDeep => write!(f, "nested deeper than {MAX_DEPTH}"),
            Error::Duplicate(k) => write!(f, "duplicate field {k:?}"),
            Error::Unknown(k) => write!(f, "unknown field {k:?}"),
            Error::Missing(k) => write!(f, "no {k:?} field"),
            Error::NotUtf8 => f.write_str("not UTF-8"),
        }
    }
}

impl std::error::Error for Error {}

struct Scanner<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Scanner<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn expect(&mut self, c: u8, what: &'static str) -> Result<(), Error> {
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            Err(Error::Syntax(self.i, what))
        }
    }

    /// A JSON string; returns its raw (still escaped) contents.
    fn string(&mut self) -> Result<&'a [u8], Error> {
        self.expect(b'"', "a string")?;
        let start = self.i;
        loop {
            match self.peek() {
                None => return Err(Error::Syntax(self.i, "the end of a string")),
                Some(b'"') => {
                    let s = &self.b[start..self.i];
                    self.i += 1;
                    return Ok(s);
                }
                Some(b'\\') => {
                    self.i += 2;
                    if self.i > self.b.len() {
                        return Err(Error::Syntax(self.i, "an escape"));
                    }
                }
                Some(c) if c < 0x20 => {
                    return Err(Error::Syntax(self.i, "no control character in a string"))
                }
                Some(_) => self.i += 1,
            }
        }
    }

    fn value(&mut self, depth: usize) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        self.ws();
        match self.peek() {
            Some(b'{') => {
                self.object(depth)?;
            }
            Some(b'[') => {
                self.i += 1;
                self.ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(());
                }
                loop {
                    self.value(depth + 1)?;
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(());
                        }
                        _ => return Err(Error::Syntax(self.i, "',' or ']'")),
                    }
                }
            }
            Some(b'"') => {
                self.string()?;
            }
            Some(b't') => self.literal(b"true")?,
            Some(b'f') => self.literal(b"false")?,
            Some(b'n') => self.literal(b"null")?,
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number()?,
            _ => return Err(Error::Syntax(self.i, "a value")),
        }
        Ok(())
    }

    fn literal(&mut self, lit: &'static [u8]) -> Result<(), Error> {
        if self.b[self.i..].starts_with(lit) {
            self.i += lit.len();
            Ok(())
        } else {
            Err(Error::Syntax(self.i, "a literal"))
        }
    }

    fn number(&mut self) -> Result<(), Error> {
        let start = self.i;
        while self.i < self.b.len() &&
            matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
        {
            self.i += 1;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| Error::NotUtf8)?;
        if s.parse::<f64>().is_err() || s == "-" {
            return Err(Error::Syntax(start, "a number"));
        }
        Ok(())
    }

    /// An object; returns its keys (raw, in order) after checking for duplicates.
    fn object(&mut self, depth: usize) -> Result<Vec<&'a [u8]>, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        self.expect(b'{', "'{'")?;
        let mut keys: Vec<&'a [u8]> = Vec::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(keys);
        }
        loop {
            self.ws();
            let k = self.string()?;
            if keys.contains(&k) {
                return Err(Error::Duplicate(String::from_utf8_lossy(k).into_owned()));
            }
            keys.push(k);
            self.ws();
            self.expect(b':', "':'")?;
            self.value(depth + 1)?;
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(keys);
                }
                _ => return Err(Error::Syntax(self.i, "',' or '}'")),
            }
        }
    }
}

/// Check `bytes` is exactly one JSON object with no duplicate keys anywhere, nested at most
/// [`MAX_DEPTH`] deep and followed by whitespace only. Returns the top-level keys in order
/// (unescaped only when plain ASCII, which every field name is).
pub fn object_keys(bytes: &[u8]) -> Result<Vec<String>, Error> {
    std::str::from_utf8(bytes).map_err(|_| Error::NotUtf8)?;
    let mut s = Scanner { b: bytes, i: 0 };
    s.ws();
    if s.peek() != Some(b'{') {
        return Err(Error::NotAnObject);
    }
    let keys = s.object(1)?;
    s.ws();
    if s.i != bytes.len() {
        return Err(Error::Trailing(s.i));
    }
    Ok(keys.into_iter().map(|k| String::from_utf8_lossy(k).into_owned()).collect())
}

/// [`object_keys`], then: the object has a `tag` field and every key is in `allowed(tag value)`,
/// which returns `None` for an unknown tag. The tag's value must be a plain string (read by the
/// caller's typed parse).
pub fn check_tagged(
    bytes: &[u8],
    tag: &'static str,
    allowed: impl Fn(&str) -> Option<&'static [&'static str]>,
) -> Result<(), Error> {
    let keys = object_keys(bytes)?;
    if !keys.iter().any(|k| k == tag) {
        return Err(Error::Missing(tag));
    }
    let v: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| Error::Syntax(e.column(), "valid JSON"))?;
    let kind = v.get(tag).and_then(serde_json::Value::as_str).ok_or(Error::Missing(tag))?;
    let fields = allowed(kind).ok_or_else(|| Error::Unknown(kind.to_string()))?;
    for k in &keys {
        if k != tag && !fields.contains(&k.as_str()) {
            return Err(Error::Unknown(k.clone()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_of_a_plain_object() {
        assert_eq!(object_keys(br#"{"k":"ready"}"#).unwrap(), ["k"]);
        assert_eq!(
            object_keys(b" {\"a\":[1,{\"b\":null}],\"c\":\"x\\\"y\"} \n").unwrap(),
            ["a", "c"]
        );
        assert_eq!(object_keys(b"{}").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn duplicates_trailing_depth_and_shape_refuse() {
        assert_eq!(object_keys(br#"{"a":1,"a":2}"#), Err(Error::Duplicate("a".into())));
        assert_eq!(
            object_keys(br#"{"a":{"x":1,"x":2}}"#),
            Err(Error::Duplicate("x".into())),
            "nested too"
        );
        assert_eq!(object_keys(br#"{"a":1} x"#), Err(Error::Trailing(8)));
        assert_eq!(object_keys(br#"{"a":1}{"b":2}"#), Err(Error::Trailing(7)));
        assert_eq!(object_keys(br#"[{"a":1}]"#), Err(Error::NotAnObject));
        assert_eq!(object_keys(b"\"s\""), Err(Error::NotAnObject));
        let deep = format!("{}1{}", "{\"a\":[".repeat(6), "]}".repeat(6));
        assert_eq!(object_keys(deep.as_bytes()), Err(Error::TooDeep));
        assert!(matches!(object_keys(br#"{"a":}"#), Err(Error::Syntax(5, _))));
        assert!(matches!(object_keys(br#"{"a":1,}"#), Err(Error::Syntax(_, _))));
        assert!(matches!(object_keys(b"{\"a\":\"\x01\"}"), Err(Error::Syntax(_, _))));
        assert_eq!(object_keys(&[b'{', 0xff, b'}']), Err(Error::NotUtf8));
    }

    fn fields(k: &str) -> Option<&'static [&'static str]> {
        match k {
            "ready" => Some(&[]),
            "probe" => Some(&["name", "ok", "detail"]),
            _ => None,
        }
    }

    #[test]
    fn tagged_allowlist() {
        assert_eq!(check_tagged(br#"{"k":"ready"}"#, "k", fields), Ok(()));
        assert_eq!(check_tagged(br#"{"k":"probe","name":"n","ok":true}"#, "k", fields), Ok(()));
        assert_eq!(
            check_tagged(br#"{"k":"ready","extra":1}"#, "k", fields),
            Err(Error::Unknown("extra".into()))
        );
        assert_eq!(
            check_tagged(br#"{"k":"nope"}"#, "k", fields),
            Err(Error::Unknown("nope".into()))
        );
        assert_eq!(check_tagged(br#"{"name":"n"}"#, "k", fields), Err(Error::Missing("k")));
        assert_eq!(check_tagged(br#"{"k":1}"#, "k", fields), Err(Error::Missing("k")));
        assert_eq!(
            check_tagged(br#"{"k":"ready","k":"ready"}"#, "k", fields),
            Err(Error::Duplicate("k".into()))
        );
    }
}
