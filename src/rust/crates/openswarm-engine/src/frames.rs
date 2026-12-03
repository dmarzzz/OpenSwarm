//! Frames: what a world shows the page of its state (a port of the lab's `tasks/frames.py`).
//!
//! A frame is the data of one `task.frame` event: a grid, an image already in an object store, a
//! small table or a text. The engine checks every frame here (nothing trusts the world) and
//! throttles frames by game time so a replay emits the same ones:
//! - a frame is at most [`MAX_FRAME_BYTES`] of compact JSON; a grid at most [`MAX_CELLS`] cells,
//!   [`MAX_PALETTE`] colours;
//! - at most one frame every [`SLOT_MS`] of game time; a frame that arrives early waits, and a
//!   newer frame of the same id replaces a waiting one;
//! - at most [`MAX_IDS`] ids and [`MAX_FRAMES`] frames per game, counting the waiting ones (a frame
//!   reserves its id and its place when it begins to wait, so the waiting list is bounded too);
//!   what is over is dropped when offered; the lab counts only emitted frames, so a world there
//!   could queue without bound.
//! - at the close every waiting frame is emitted.

use serde_json::{Map, Value};

use crate::py::{json_size, take_chars};

/// Largest frame, in bytes of compact JSON.
pub const MAX_FRAME_BYTES: usize = 32 * 1024;
/// Most cells in a grid.
pub const MAX_CELLS: i64 = 256 * 256;
/// Longest grid side.
pub const MAX_SIDE: i64 = 256;
/// Most palette colours.
pub const MAX_PALETTE: usize = 64;
/// Most distinct frame ids per game.
pub const MAX_IDS: usize = 64;
/// Most frames per game.
pub const MAX_FRAMES: usize = 4000;
/// Game ms between two frames.
pub const SLOT_MS: i64 = 250;
/// Longest text frame.
pub const MAX_TEXT: usize = 2000;
/// Table limits: rows, columns, characters per cell.
pub const MAX_TABLE_ROWS: usize = 50;
/// Most table columns.
pub const MAX_TABLE_COLS: usize = 16;
/// Most characters in a table cell.
pub const MAX_CELL_TEXT: usize = 200;
/// The event kind of a frame.
pub const KIND: &str = "task.frame";
/// Image types a frame may name.
pub const IMAGE_TYPES: &[&str] =
    &["image/png", "image/jpeg", "image/webp", "image/gif", "image/svg+xml"];

fn whole(v: Option<&Value>, what: &str, lo: i64, hi: i64) -> Result<i64, String> {
    match v.and_then(Value::as_i64) {
        Some(n) if (lo..=hi).contains(&n) => Ok(n),
        _ => Err(format!("{what} must be a whole number from {lo} to {hi}")),
    }
}

fn title(v: Option<&Value>) -> Result<Value, String> {
    match v {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::String(s)) => Ok(Value::String(take_chars(s, 120))),
        _ => Err("title must be text or null".into()),
    }
}

fn is_frame_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() &&
        b.len() <= 64 &&
        b[0].is_ascii_alphanumeric() &&
        b.iter().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c))
}

fn is_colour(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(u8::is_ascii_hexdigit)
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// Strict base64 (standard alphabet, padded to a multiple of 4), as Python's
/// `b64decode(validate=True)`.
fn b64decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    let chunks = b.len() / 4;
    for (i, q) in b.chunks(4).enumerate() {
        let last = i + 1 == chunks;
        let pad = q.iter().rev().take_while(|c| **c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for (j, c) in q.iter().enumerate() {
            let v = if j >= 4 - pad { 0 } else { val(*c)? };
            n = (n << 6) | v;
        }
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..3 - pad]);
    }
    Some(out)
}

fn grid(f: &Map<String, Value>, id: &str) -> Result<Map<String, Value>, String> {
    let w = whole(f.get("w"), "w", 1, MAX_SIDE)?;
    let h = whole(f.get("h"), "h", 1, MAX_SIDE)?;
    if w * h > MAX_CELLS {
        return Err(format!("a grid holds at most {MAX_CELLS} cells"));
    }
    let pal = match f.get("palette") {
        Some(Value::Array(p))
            if (1..=MAX_PALETTE).contains(&p.len()) &&
                p.iter().all(|c| c.as_str().is_some_and(is_colour)) =>
        {
            p
        }
        _ => return Err(format!("palette must be 1 to {MAX_PALETTE} colours written #rrggbb")),
    };
    let mut out = Map::new();
    out.insert("variant".into(), "grid".into());
    out.insert("id".into(), id.into());
    out.insert("title".into(), title(f.get("title"))?);
    out.insert("w".into(), w.into());
    out.insert("h".into(), h.into());
    out.insert(
        "palette".into(),
        Value::Array(
            pal.iter()
                .map(|c| Value::String(c.as_str().unwrap_or_default().to_lowercase()))
                .collect(),
        ),
    );
    let cells = (w * h) as usize;
    match (f.get("rle"), f.get("b64")) {
        (Some(r), _) if !r.is_null() => {
            let r = match r {
                Value::Array(r) if r.len() % 2 == 0 && r.len() <= 2 * cells => r,
                _ => return Err("rle must be [count, index, ...] pairs".into()),
            };
            let mut total: i64 = 0;
            for (i, pair) in r.chunks(2).enumerate() {
                match (pair[0].as_i64(), pair[1].as_i64()) {
                    (Some(n), Some(c)) if n >= 1 && (0..pal.len() as i64).contains(&c) => {
                        total = total.saturating_add(n)
                    }
                    _ => {
                        return Err(format!(
                            "rle pair {i}: a count of at least 1 and a palette index below {}",
                            pal.len()
                        ));
                    }
                }
            }
            if total != w * h {
                return Err(format!("rle covers {total} cells, the grid has {}", w * h));
            }
            out.insert("rle".into(), Value::Array(r.clone()));
        }
        (_, Some(Value::String(b))) => {
            let raw = b64decode(b).ok_or("b64 is not base64")?;
            if raw.len() != cells || raw.iter().any(|x| *x as usize >= pal.len()) {
                return Err("b64 must hold w*h bytes, each a palette index".into());
            }
            out.insert("b64".into(), Value::String(b.clone()));
        }
        _ => return Err("a grid needs rle (a list) or b64 (text)".into()),
    }
    Ok(out)
}

fn table(f: &Map<String, Value>, id: &str) -> Result<Map<String, Value>, String> {
    let cols = match f.get("columns") {
        Some(Value::Array(c))
            if (1..=MAX_TABLE_COLS).contains(&c.len()) && c.iter().all(Value::is_string) =>
        {
            c
        }
        _ => return Err(format!("columns must be 1 to {MAX_TABLE_COLS} names")),
    };
    let rows = match f.get("rows") {
        Some(Value::Array(r)) if r.len() <= MAX_TABLE_ROWS => r,
        _ => return Err(format!("rows must be a list of at most {MAX_TABLE_ROWS} rows")),
    };
    let mut clean = Vec::with_capacity(rows.len());
    for row in rows {
        let row = match row {
            Value::Array(r) if r.len() <= MAX_TABLE_COLS => r,
            _ => return Err(format!("a row is a list of at most {MAX_TABLE_COLS} cells")),
        };
        let mut cells = Vec::with_capacity(row.len());
        for c in row {
            match c {
                Value::Null | Value::Number(_) => cells.push(c.clone()),
                Value::String(s) => cells.push(Value::String(take_chars(s, MAX_CELL_TEXT))),
                _ => return Err("a table cell is text, a number or null".into()),
            }
        }
        clean.push(Value::Array(cells));
    }
    let mut out = Map::new();
    out.insert("variant".into(), "table".into());
    out.insert("id".into(), id.into());
    out.insert("title".into(), title(f.get("title"))?);
    out.insert(
        "columns".into(),
        Value::Array(
            cols.iter()
                .map(|c| Value::String(take_chars(c.as_str().unwrap_or_default(), MAX_CELL_TEXT)))
                .collect(),
        ),
    );
    out.insert("rows".into(), Value::Array(clean));
    Ok(out)
}

fn text(f: &Map<String, Value>, id: &str) -> Result<Map<String, Value>, String> {
    let Some(Value::String(t)) = f.get("text") else {
        return Err("a text frame needs text".into())
    };
    let mut out = Map::new();
    out.insert("variant".into(), "text".into());
    out.insert("id".into(), id.into());
    out.insert("title".into(), title(f.get("title"))?);
    out.insert("text".into(), Value::String(take_chars(t, MAX_TEXT)));
    Ok(out)
}

fn image(f: &Map<String, Value>, id: &str) -> Result<Map<String, Value>, String> {
    let sha = match f.get("sha256") {
        Some(Value::String(s)) if is_sha256(s) => s.clone(),
        _ => return Err("an image frame names its object by sha256 (64 hex)".into()),
    };
    let ty = match f.get("type").and_then(Value::as_str) {
        Some(t) if IMAGE_TYPES.contains(&t) => t.to_string(),
        _ => return Err(format!("type must be one of {}", IMAGE_TYPES.join(", "))),
    };
    let mut out = Map::new();
    out.insert("variant".into(), "image".into());
    out.insert("id".into(), id.into());
    out.insert("title".into(), title(f.get("title"))?);
    out.insert("sha256".into(), sha.into());
    out.insert("type".into(), ty.into());
    for k in ["w", "h"] {
        let v = match f.get(k) {
            None | Some(Value::Null) => Value::Null,
            v => whole(v, k, 1, 8192)?.into(),
        };
        out.insert(k.into(), v);
    }
    Ok(out)
}

/// The clean frame, or why it is refused. Ids, colours and digests are matched strictly (the lab's
/// Python regexes also let one trailing newline through; ours do not).
pub fn check(frame: &Value) -> Result<Value, String> {
    let Value::Object(f) = frame else { return Err("a frame is an object".into()) };
    let variant = f.get("variant").and_then(Value::as_str).unwrap_or_default();
    if !["grid", "image", "table", "text"].contains(&variant) {
        return Err("variant must be one of grid, image, table, text".into());
    }
    let id = match f.get("id") {
        Some(Value::String(s)) if is_frame_id(s) => s.as_str(),
        _ => {
            return Err(
                "id must be 1 to 64 of A-Z a-z 0-9 . _ - (starting with a letter or digit)".into()
            )
        }
    };
    let clean = Value::Object(match variant {
        "grid" => grid(f, id)?,
        "table" => table(f, id)?,
        "text" => text(f, id)?,
        _ => image(f, id)?,
    });
    if json_size(&clean) > MAX_FRAME_BYTES {
        return Err(format!("a frame is at most {MAX_FRAME_BYTES} bytes of JSON"));
    }
    Ok(clean)
}

/// What [`Throttle::offer`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offer {
    /// Emit it now.
    Now,
    /// It waits for the next slot.
    Wait,
    /// Dropped, with the reason.
    Dropped(String),
}

/// The frame slots of one engine, by game time only (so a replay makes the same choices).
#[derive(Debug, Clone, Default)]
pub struct Throttle {
    next_ms: i64,
    /// Ids emitted or waiting.
    ids: Vec<String>,
    emitted: usize,
    /// Frames dropped by the limits.
    pub dropped: usize,
    /// `(id, actor, frame)` in the order they began waiting.
    waiting: Vec<(String, String, Value)>,
}

fn frame_id(frame: &Value) -> String {
    frame.get("id").and_then(Value::as_str).unwrap_or_default().to_string()
}

impl Throttle {
    /// Why a new frame (not one replacing a waiting frame of its id) has no room, counting the
    /// waiting frames.
    fn room(&self, id: &str) -> Option<String> {
        if !self.ids.iter().any(|i| i == id) && self.ids.len() >= MAX_IDS {
            return Some(format!("at most {MAX_IDS} frame ids per attempt"));
        }
        if self.emitted + self.waiting.len() >= MAX_FRAMES {
            return Some(format!("at most {MAX_FRAMES} frames per attempt"));
        }
        None
    }

    fn reserve(&mut self, id: &str) {
        if !self.ids.iter().any(|i| i == id) {
            self.ids.push(id.to_string());
        }
    }

    fn take(&mut self, now_ms: i64) {
        self.emitted += 1;
        self.next_ms = now_ms + SLOT_MS;
    }

    /// Offer a checked frame at game time `now_ms`.
    pub fn offer(&mut self, now_ms: i64, actor: &str, frame: Value) -> Offer {
        let id = frame_id(&frame);
        if let Some(w) = self.waiting.iter_mut().find(|w| w.0 == id) {
            // the newer state replaces the waiting one, which keeps its place (and its reserved
            // room)
            w.1 = actor.to_string();
            w.2 = frame;
            return Offer::Wait;
        }
        if let Some(why) = self.room(&id) {
            self.dropped += 1;
            return Offer::Dropped(why);
        }
        self.reserve(&id);
        if now_ms >= self.next_ms && self.waiting.is_empty() {
            self.take(now_ms);
            return Offer::Now;
        }
        self.waiting.push((id, actor.to_string(), frame));
        Offer::Wait
    }

    /// The game time at which the next waiting frame may go, if one waits.
    pub fn slot(&self) -> Option<i64> {
        (!self.waiting.is_empty()).then_some(self.next_ms)
    }

    /// The frame (at most one) to emit at `now_ms`, as `(actor, frame)`. A waiting frame has its
    /// room already.
    pub fn due(&mut self, now_ms: i64) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        if !self.waiting.is_empty() && now_ms >= self.next_ms {
            let (_, actor, frame) = self.waiting.remove(0);
            self.take(now_ms);
            out.push((actor, frame));
        }
        out
    }

    /// Every waiting frame, for the close.
    pub fn flush(&mut self, now_ms: i64) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        for (_, actor, frame) in std::mem::take(&mut self.waiting) {
            self.take(now_ms);
            out.push((actor, frame));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frames_are_checked() {
        let t = check(&json!({"variant": "table", "id": "echo", "title": "echo", "columns": ["team", "points"],
                               "rows": [["team-1", 0]]}))
        .unwrap();
        assert_eq!(
            openswarm_proto::canonical(&t),
            r#"{"columns":["team","points"],"id":"echo","rows":[["team-1",0]],"title":"echo","variant":"table"}"#
        );
        assert_eq!(check(&json!(3)).unwrap_err(), "a frame is an object");
        assert_eq!(
            check(&json!({"variant": "video", "id": "x"})).unwrap_err(),
            "variant must be one of grid, image, table, text"
        );
        assert!(check(&json!({"variant": "text", "id": "-x", "text": "a"})).is_err());
        let g = check(&json!({"variant": "grid", "id": "g", "w": 2, "h": 1, "palette": ["#FFFFFF", "#000000"], "rle": [1, 0, 1, 1]})).unwrap();
        assert_eq!(g["palette"], json!(["#ffffff", "#000000"]));
        assert_eq!(
            check(&json!({"variant": "grid", "id": "g", "w": 2, "h": 1, "palette": ["#ffffff"], "rle": [2, 1]}))
                .unwrap_err(),
            "rle pair 0: a count of at least 1 and a palette index below 1"
        );
        assert!(
            check(
                &json!({"variant": "grid", "id": "g", "w": 2, "h": 1, "palette": ["#ffffff", "#000000"], "b64": "AAE="})
            )
            .is_ok()
        );
        assert_eq!(
            check(&json!({"variant": "grid", "id": "g", "w": 2, "h": 1, "palette": ["#ffffff"], "b64": "A$=="}))
                .unwrap_err(),
            "b64 is not base64"
        );
        let big = "x".repeat(40_000);
        assert_eq!(
            check(&json!({"variant": "text", "id": "t", "text": big})).unwrap()["text"]
                .as_str()
                .unwrap()
                .len(),
            MAX_TEXT
        );
    }

    #[test]
    fn base64_is_strict() {
        assert_eq!(b64decode("AAE=").unwrap(), vec![0, 1]);
        assert_eq!(b64decode("QUJD").unwrap(), b"ABC");
        assert_eq!(b64decode("").unwrap(), Vec::<u8>::new());
        assert!(b64decode("QUJ").is_none());
        assert!(b64decode("Q=JD").is_none());
        assert!(b64decode("QQ==QUJD").is_none());
    }

    #[test]
    fn throttle_keeps_one_frame_per_slot_and_the_newest_of_an_id() {
        let mut th = Throttle::default();
        let f = |id: &str, n: i64| json!({"id": id, "n": n});
        assert_eq!(th.offer(0, "arena", f("a", 1)), Offer::Now);
        assert_eq!(th.offer(10, "arena", f("a", 2)), Offer::Wait);
        assert_eq!(th.offer(20, "arena", f("b", 1)), Offer::Wait);
        assert_eq!(th.offer(30, "arena", f("a", 3)), Offer::Wait);
        assert_eq!(th.slot(), Some(250));
        assert!(th.due(249).is_empty());
        assert_eq!(th.due(250), vec![("arena".to_string(), f("a", 3))]);
        assert_eq!(th.slot(), Some(500));
        assert_eq!(th.flush(300), vec![("arena".to_string(), f("b", 1))]);
        assert_eq!(th.slot(), None);
    }

    #[test]
    fn waiting_frames_count_against_the_limits() {
        let f = |id: String| json!({"id": id});
        // distinct ids at one game time: the first goes now, the next 63 wait, the 65th id is
        // dropped when offered
        let mut th = Throttle::default();
        assert_eq!(th.offer(0, "arena", f("f0".into())), Offer::Now);
        for k in 1..MAX_IDS {
            assert_eq!(th.offer(0, "arena", f(format!("f{k}"))), Offer::Wait);
        }
        let over = Offer::Dropped(format!("at most {MAX_IDS} frame ids per attempt"));
        assert_eq!(th.offer(0, "arena", f("one-too-many".into())), over);
        // a waiting id is replaced, not counted again
        assert_eq!(th.offer(0, "arena", f("f1".into())), Offer::Wait);
        assert_eq!(th.dropped, 1);
        assert_eq!(th.flush(0).len(), MAX_IDS - 1);
        assert_eq!(th.offer(0, "arena", f("one-too-many".into())), over);
        // frames: emitted and waiting together stay within MAX_FRAMES; every reserved frame is
        // emitted
        let mut th = Throttle::default();
        let mut emitted = 0;
        for k in 0..MAX_FRAMES {
            let g = k as i64 * SLOT_MS;
            emitted += th.due(g).len();
            if th.offer(g, "arena", f(format!("f{}", k % 2))) == Offer::Now {
                emitted += 1;
            }
        }
        emitted += th.flush(MAX_FRAMES as i64 * SLOT_MS).len();
        assert_eq!(emitted, MAX_FRAMES);
        let over = Offer::Dropped(format!("at most {MAX_FRAMES} frames per attempt"));
        assert_eq!(th.offer(i64::MAX / 2, "arena", f("f0".into())), over);
    }
}
