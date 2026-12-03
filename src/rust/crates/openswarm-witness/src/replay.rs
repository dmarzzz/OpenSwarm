//! The independent replay: a fresh `Engine` over the pinned config and a caller-provided `World`
//! (the accepted replay slot stream as a [`StreamWorld`]), fed the sealed `inputs.jsonl`
//! (`openswarm_record::strict::inputs`), compared byte for byte with the sealed `events.jsonl` and
//! `final.json` (`openswarm_engine::compare`).
//!
//! The record is read exactly as `openswarm replay` reads it: C2's `safe` reads (no follow, one
//! link, bounded, unchanged while read) and the shared strict validators
//! (`openswarm_record::replay::v1::{inputs, events, final_state}`); no second parser exists here.
//! The inputs are fed with the development replay's sequencing (`open`, `act`, `close`, then the
//! time limit or the recorded close). A mismatch is a verdict, not an error; a world or record
//! fault is [`WitnessError::Replay`]. [`write_verdict`] publishes `world-verdict.json` once.
// OWNER: replay. `StreamWorld` is the smallest line-world-over-UnixStream adapter (ports
// `openswarm-world-transport/src/program.rs` checks); to move to the transport crate.
// FOLLOW-UP: move `StreamWorld` to openswarm-world-transport as `LineWorld<StreamCarrier>`.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead as _, BufReader, Write as _},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

use openswarm_engine::{
    compare, default_budget,
    py::{json_size, py_float_of, take_chars},
    ActOutcome, Effect, Engine, Recorder, State, Wake, World, WorldError, WorldInfo, WorldResult,
};
use openswarm_proto::{canonical, world_limits as lim, Event, Input, TOPICS, WORLD_API};
use openswarm_record::{
    files, publish,
    replay::{v1, FirstMismatch},
    safe::{self, Budget},
    RecordError,
};
use openswarm_world_transport::{MAX_EFFECTS, MAX_STUB, MAX_WAKE, RESERVED_KINDS};
use serde_json::{json, Map, Value};

use crate::{PinnedConfig, Verdict, WitnessError, VERDICT};

/// How the replay guest is named in `replay.json`'s `world`.
pub const REPLAY_WORLD_NAME: &str = "guest:world-replay";

/// How a replay ended.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplayOutcome {
    /// Every event and the final state matched.
    Matched {
        /// Inputs fed.
        inputs: u64,
        /// Events compared.
        events: u64,
    },
    /// The first difference.
    Mismatch(FirstMismatch),
}

impl ReplayOutcome {
    /// `true` for [`ReplayOutcome::Matched`].
    pub fn matched(&self) -> bool {
        matches!(self, ReplayOutcome::Matched { .. })
    }

    /// The first mismatch, when there was one.
    pub fn first_mismatch(&self) -> Option<&FirstMismatch> {
        match self {
            ReplayOutcome::Matched { .. } => None,
            ReplayOutcome::Mismatch(m) => Some(m),
        }
    }

    /// `replay.json`'s document for this outcome (the `RecordError::Mismatch` shape on a mismatch).
    pub fn record_verdict(&self) -> openswarm_record::replay::Verdict {
        match self {
            ReplayOutcome::Matched { inputs, events } => openswarm_record::replay::Verdict {
                matched: true,
                events: *events as usize,
                inputs: *inputs as usize,
                first_mismatch: None,
                error: None,
                refused: None,
                world: vec![REPLAY_WORLD_NAME.into()],
                record_format: Some(openswarm_record::format::RecordFormat::current()),
            },
            ReplayOutcome::Mismatch(m) => openswarm_record::replay::Verdict {
                matched: false,
                events: 0,
                inputs: 0,
                first_mismatch: Some(m.clone()),
                error: None,
                refused: None,
                world: vec![REPLAY_WORLD_NAME.into()],
                record_format: None,
            },
        }
    }
}

fn world_fault(why: impl Into<String>) -> WitnessError {
    WitnessError::Replay(RecordError::World {
        name: REPLAY_WORLD_NAME.into(),
        why: why.into(),
        source: None,
    })
}

/// Replay `run` (the sealed record) through `world` with `config`: `Matched` or `Mismatch`; a
/// record or world fault is `WitnessError::Replay`.
pub fn verify(
    config: &PinnedConfig,
    run: &Path,
    world: Box<dyn World>,
) -> Result<ReplayOutcome, WitnessError> {
    let mut budget = Budget::new(safe::MAX_EVIDENCE_BYTES);
    let inputs = v1::inputs(run, &mut budget).map_err(WitnessError::Replay)?;
    let events = v1::events(run, inputs.len() as u64, &mut budget).map_err(WitnessError::Replay)?;
    let recorded_final =
        v1::final_state(run, &inputs, &events, &mut budget).map_err(WitnessError::Replay)?;
    let (applied, got, got_final) = feed(config, world, &inputs, &recorded_final)?;
    for (i, (rec, app)) in inputs.iter().zip(&applied).enumerate() {
        let (a, b) = (input_line(rec), input_line(app));
        if a != b {
            return Err(WitnessError::Replay(RecordError::Validation {
                file: files::INPUTS,
                line: Some(i + 1),
                seq: Some(rec.seq),
                field: None,
                why: "does not match the input the engine applied".into(),
            }));
        }
    }
    if applied.len() != inputs.len() {
        return Err(WitnessError::Replay(RecordError::Validation {
            file: files::INPUTS,
            line: None,
            seq: None,
            field: None,
            why: format!("{} inputs recorded, the engine applied {}", inputs.len(), applied.len()),
        }));
    }
    Ok(match compare(&events, &recorded_final, &got, &got_final) {
        None => ReplayOutcome::Matched { inputs: inputs.len() as u64, events: events.len() as u64 },
        Some(m) => ReplayOutcome::Mismatch(FirstMismatch {
            index: m.index,
            what: m.what.into(),
            expected: m.expected,
            got: m.got,
        }),
    })
}

fn input_line(i: &Input) -> String {
    canonical(&serde_json::to_value(i).unwrap_or(Value::Null))
}

/// Feed the inputs to a fresh engine over the pinned config, byte-identical (no epoch), with the
/// development replay's sequencing: `(applied inputs, events, final state)`.
fn feed(
    config: &PinnedConfig,
    world: Box<dyn World>,
    inputs: &[Input],
    recorded: &Value,
) -> Result<(Vec<Input>, Vec<Event>, Value), WitnessError> {
    let rec = Recorder::new();
    let mut eng = Engine::new(&Value::Object(config.engine_config.clone()), world, rec.sinks())
        .map_err(|e| world_fault(e.to_string()))?;
    let mut last = 0;
    for i in inputs {
        last = i.t;
        match i.k.as_str() {
            "open" => {
                eng.open(i.t);
            }
            "act" => {
                // with the recorded request id (SPEC §3.2): the replayed input line is the record's
                eng.act_for(
                    i.t,
                    i.agent.as_deref().unwrap_or_default(),
                    i.body.as_ref().unwrap_or(&Value::Null),
                    i.req.as_deref(),
                );
            }
            "close" => {
                eng.close(i.t, i.why.as_deref().unwrap_or("closed"));
            }
            _ => {}
        }
        if let Some(h) = eng.halted() {
            return Err(world_fault(format!("the replay engine halted: {}", h.message())));
        }
    }
    match eng.state() {
        State::Open => {
            if let Some(o) = eng.opened() {
                eng.advance(o + eng.duration_ms());
            }
        }
        State::Waiting if recorded["state"] == "closed" => {
            eng.close(last, recorded["closeReason"].as_str().unwrap_or("closed"));
        }
        _ => {}
    }
    if let Some(why) = eng.failed() {
        return Err(world_fault(why.to_string()));
    }
    let fin = eng.final_state();
    Ok((rec.inputs(), rec.events(), fin))
}

/// Publish `name` in `run` exactly once: a temporary created new beside it through the directory's
/// verified descriptor ([`publish::open_dir`]), written, fsynced, hard-linked to `name` (which
/// fails if `name` exists: never an overwrite), unlinked, the directory fsynced.
pub fn publish_once(run: &Path, name: &str, bytes: &[u8]) -> Result<(), WitnessError> {
    use rustix::fs::{AtFlags, Mode, OFlags};
    let path = run.join(name);
    let durability = |op: &'static str, e: std::io::Error| {
        WitnessError::Storage(RecordError::Durability { path: path.clone(), op, source: e })
    };
    let os = |e: rustix::io::Errno| std::io::Error::from_raw_os_error(e.raw_os_error());
    let dir = publish::open_dir(run)?;
    let tmp = format!(".{name}.{}.once", std::process::id());
    let fd = rustix::fs::openat(
        &dir,
        tmp.as_str(),
        OFlags::WRONLY |
            OFlags::CREATE |
            OFlags::EXCL |
            OFlags::NOFOLLOW |
            OFlags::NONBLOCK |
            OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(|e| durability("create", os(e)))?;
    let result = (|| {
        let mut f = std::fs::File::from(fd);
        f.write_all(bytes).map_err(|e| durability("write", e))?;
        f.sync_all().map_err(|e| durability("fsync", e))?;
        drop(f);
        rustix::fs::linkat(&dir, tmp.as_str(), &dir, name, AtFlags::empty()).map_err(|e| {
            if e == rustix::io::Errno::EXIST {
                WitnessError::refused("verdict", format!("{name} is already published"))
            } else {
                durability("link", os(e))
            }
        })?;
        rustix::fs::fsync(&dir).map_err(|e| durability("fsync directory", os(e)))
    })();
    if let Err(e) = rustix::fs::unlinkat(&dir, tmp.as_str(), AtFlags::empty()) &&
        e != rustix::io::Errno::NOENT
    {
        tracing::warn!(file = %tmp, error = %e, "the pending file could not be removed");
    }
    result
}

/// Publish `world-verdict.json` (`openswarm.world-verdict.v1`) in `run`, once; a second call is
/// `WitnessError::Refused`.
pub fn write_verdict(run: &Path, verdict: &Verdict) -> Result<(), WitnessError> {
    if verdict.schema != crate::VERDICT_SCHEMA {
        return Err(WitnessError::refused("verdict", "not the world verdict schema"));
    }
    let mut text = canonical(
        &serde_json::to_value(verdict)
            .map_err(|e| WitnessError::refused("verdict", format!("encode: {e}")))?,
    )
    .into_bytes();
    text.push(b'\n');
    publish_once(run, VERDICT, &text)
}

/// Publish `replay.json` in `run`, once, pretty-printed as `openswarm replay` writes it.
pub fn write_replay_verdict(
    run: &Path,
    verdict: &openswarm_record::replay::Verdict,
) -> Result<(), WitnessError> {
    let mut text = serde_json::to_vec_pretty(verdict)
        .map_err(|e| WitnessError::refused("verdict", format!("encode: {e}")))?;
    text.push(b'\n');
    publish_once(run, files::REPLAY, &text)
}

// ---- StreamWorld
// ----------------------------------------------------------------------------------------------------

fn is_plain_name(s: &str, limit: usize) -> bool {
    !s.is_empty() &&
        s.len() <= limit &&
        s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
}

fn err<T>(why: impl Into<String>) -> WorldResult<T> {
    Err(WorldError(why.into()))
}

/// A world whose program speaks the world protocol (SPEC §4.3) over one Unix stream: per-call
/// read/write deadlines, bounded answer lines, every answer and effect checked as the process
/// transport checks them; `shutdown(Both)` on drop.
pub struct StreamWorld {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    call: Duration,
    init: Duration,
    /// The deadline the socket currently carries (set once per change, not per call).
    armed: Option<Duration>,
    next_id: u64,
    last_t: i64,
    dead: Option<String>,
    agents: BTreeSet<String>,
    wake_targets: BTreeSet<String>,
    duration_ms: i64,
}

impl StreamWorld {
    /// Over an already accepted, peer-checked stream, with the protocol's deadlines
    /// (`CALL_MS` per call, `INIT_MS` for `hello`).
    pub fn new(stream: UnixStream) -> Self {
        Self::with_deadlines(
            stream,
            Duration::from_millis(lim::CALL_MS),
            Duration::from_millis(lim::INIT_MS),
        )
    }

    /// As [`StreamWorld::new`] with explicit deadlines (tests).
    pub fn with_deadlines(stream: UnixStream, call: Duration, init: Duration) -> Self {
        let reader = stream.try_clone().map(BufReader::new);
        let (writer, reader) = match reader {
            Ok(r) => (stream, r),
            Err(e) => {
                // a stream that cannot be cloned is dead on arrival; every call will say so
                let mut dead = Self::closed(stream);
                dead.dead = Some(format!("the stream could not be shared: {e}"));
                return dead;
            }
        };
        StreamWorld {
            writer,
            reader,
            call,
            init,
            armed: None,
            next_id: 0,
            last_t: 0,
            dead: None,
            agents: BTreeSet::new(),
            wake_targets: BTreeSet::new(),
            duration_ms: 600_000,
        }
    }

    fn closed(stream: UnixStream) -> Self {
        let _ = stream.shutdown(Shutdown::Both);
        let reader = BufReader::with_capacity(
            1,
            stream.try_clone().unwrap_or_else(|_| {
                // a second failure: the pair is unusable; any read answers EOF
                UnixStream::pair().map(|(a, _)| a).unwrap_or_else(|_| unreachable_stream())
            }),
        );
        StreamWorld {
            writer: stream,
            reader,
            call: Duration::from_millis(1),
            init: Duration::from_millis(1),
            armed: None,
            next_id: 0,
            last_t: 0,
            dead: Some("closed".into()),
            agents: BTreeSet::new(),
            wake_targets: BTreeSet::new(),
            duration_ms: 600_000,
        }
    }

    fn kill(&mut self, why: &str) {
        if self.dead.is_none() {
            self.dead = Some(why.to_string());
        }
        let _ = self.writer.shutdown(Shutdown::Both);
    }

    /// One request and its answer: `(result, effects)`. Any failure closes the stream.
    fn call(
        &mut self,
        op: &str,
        t: Option<i64>,
        args: Value,
        read_only: bool,
    ) -> WorldResult<(Value, Vec<Effect>)> {
        let r = self.call_inner(op, t, args, read_only);
        if let Err(e) = &r {
            self.kill(&e.0);
        }
        r
    }

    fn call_inner(
        &mut self,
        op: &str,
        t: Option<i64>,
        args: Value,
        read_only: bool,
    ) -> WorldResult<(Value, Vec<Effect>)> {
        if let Some(why) = &self.dead {
            return err(format!("the replay guest stream is closed: {why}"));
        }
        if let Some(t) = t {
            self.last_t = t;
        }
        self.next_id += 1;
        let id = self.next_id;
        let mut req = Map::new();
        req.insert("id".into(), id.into());
        req.insert("op".into(), op.into());
        req.insert("t".into(), self.last_t.into());
        if let Value::Object(a) = args {
            req.extend(a);
        }
        let mut line = serde_json::to_vec(&Value::Object(req)).unwrap_or_default();
        line.push(b'\n');
        let deadline = if op == "hello" { self.init } else { self.call };
        let ms = deadline.as_millis();
        if self.armed != Some(deadline) {
            // a stream the peer has torn down refuses the option: the guest is gone
            self.writer
                .set_write_timeout(Some(deadline))
                .and_then(|()| self.reader.get_ref().set_read_timeout(Some(deadline)))
                .map_err(|e| {
                    WorldError(format!("the replay guest stream is unusable for {op}: {e}"))
                })?;
            self.armed = Some(deadline);
        }
        if let Err(e) = self.writer.write_all(&line).and_then(|()| self.writer.flush()) {
            return err(if e.kind() == std::io::ErrorKind::WouldBlock {
                format!("{op} was not read within {ms} ms")
            } else {
                format!("the replay guest is not reading: {e}")
            });
        }
        let answer = self.read_answer(op, ms)?;
        let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&answer) else {
            return err(format!("the answer to {op} is not a JSON object"));
        };
        if doc.get("id").and_then(Value::as_u64) != Some(id) {
            return err(format!("the answer to {op} has the wrong id"));
        }
        match doc.get("ok") {
            Some(Value::Bool(true)) => {}
            Some(Value::Bool(false)) => {
                let why = doc.get("error").and_then(Value::as_str).unwrap_or("no reason given");
                return err(format!("the world raised in {op}: {}", take_chars(why, 400)));
            }
            _ => return err(format!("the answer to {op} has no ok")),
        }
        let effects = match doc.get("effects") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) if a.len() <= MAX_EFFECTS => a.clone(),
            Some(_) => return err(format!("effects must be a list of at most {MAX_EFFECTS}")),
        };
        if read_only && !effects.is_empty() {
            return err(format!("{op} may not have effects"));
        }
        let effects = effects.iter().map(|e| self.effect(e)).collect::<WorldResult<Vec<_>>>()?;
        Ok((doc.get("result").cloned().unwrap_or(Value::Null), effects))
    }

    /// One answer line of at most `MAX_ANSWER` bytes (without the newline) within the deadline.
    fn read_answer(&mut self, op: &str, ms: u128) -> WorldResult<Vec<u8>> {
        let mut line = Vec::new();
        loop {
            let buf = match self.reader.fill_buf() {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return err(format!("{op} took longer than {ms} ms"));
                }
                Err(e) => return err(format!("reading the answer to {op}: {e}")),
            };
            if buf.is_empty() {
                return err(format!("the replay guest closed the stream during {op}"));
            }
            match buf.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    line.extend_from_slice(&buf[..i]);
                    self.reader.consume(i + 1);
                    if line.len() > lim::MAX_ANSWER {
                        return err(format!("an answer to {op} is over {} bytes", lim::MAX_ANSWER));
                    }
                    return Ok(line);
                }
                None => {
                    let n = buf.len();
                    line.extend_from_slice(buf);
                    self.reader.consume(n);
                    if line.len() > lim::MAX_ANSWER {
                        return err(format!("an answer to {op} is over {} bytes", lim::MAX_ANSWER));
                    }
                }
            }
        }
    }

    fn actor(&self, v: Option<&Value>) -> WorldResult<String> {
        match v.and_then(Value::as_str) {
            Some(a) if a == "arena" || self.agents.contains(a) => Ok(a.to_string()),
            Some(a) => err(format!(
                "actor {} is neither arena nor an agent of the game",
                take_chars(a, 64)
            )),
            None => err("an effect needs an actor"),
        }
    }

    fn wake(&self, v: Option<&Value>) -> WorldResult<Vec<Wake>> {
        let bad = || {
            err(format!("wake is a list of at most {MAX_WAKE} [agent, \"*\" or team, topic] pairs"))
        };
        let list = match v {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Array(a)) if a.len() <= MAX_WAKE => a,
            Some(_) => return bad(),
        };
        let mut out = Vec::with_capacity(list.len());
        for w in list {
            match w.as_array().map(Vec::as_slice) {
                Some([Value::String(who), Value::String(topic)])
                    if self.wake_targets.contains(who) && TOPICS.contains(&topic.as_str()) =>
                {
                    out.push((who.clone(), topic.clone()));
                }
                _ => return bad(),
            }
        }
        Ok(out)
    }

    fn effect(&self, e: &Value) -> WorldResult<Effect> {
        let Some((op, body)) = e.as_object().filter(|m| m.len() == 1).and_then(|m| m.iter().next())
        else {
            return err("an effect is an object with one key");
        };
        let Value::Object(b) = body else {
            return err(format!("the {} effect must be an object", take_chars(op, 20)));
        };
        match op.as_str() {
            "emit" => {
                let actor = self.actor(b.get("actor"))?;
                let kind = b.get("kind").and_then(Value::as_str).unwrap_or_default();
                if !is_plain_name(kind, 40) ||
                    !kind.starts_with("task.") ||
                    RESERVED_KINDS.contains(&kind)
                {
                    return err(format!(
                        "an event kind is a plain name starting \"task.\" (not {}): {}",
                        RESERVED_KINDS.join(", "),
                        take_chars(kind, 40)
                    ));
                }
                let data = match b.get("data") {
                    Some(d @ Value::Object(_)) if json_size(d) <= lim::MAX_DATA => d.clone(),
                    _ => {
                        return err(format!(
                            "event data is an object of at most {} bytes",
                            lim::MAX_DATA
                        ));
                    }
                };
                Ok(Effect::Emit {
                    actor,
                    kind: kind.to_string(),
                    data,
                    wake: self.wake(b.get("wake"))?,
                })
            }
            "post" => {
                let actor = self.actor(b.get("actor"))?;
                let (Some(Value::String(type_)), Some(Value::String(summary))) =
                    (b.get("type"), b.get("summary"))
                else {
                    return err("a post needs type and summary (text)");
                };
                let data = match b.get("data") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(d)) => d.clone(),
                    Some(_) => return err("post data is an object"),
                };
                let mut whole = Map::new();
                whole.insert("type".into(), type_.clone().into());
                whole.insert("move".into(), summary.clone().into());
                whole.extend(data.clone());
                if json_size(&Value::Object(whole)) > lim::MAX_DATA {
                    return err(format!(
                        "event data is an object of at most {} bytes",
                        lim::MAX_DATA
                    ));
                }
                Ok(Effect::Post {
                    actor,
                    type_: type_.clone(),
                    summary: summary.clone(),
                    data,
                    wake: self.wake(b.get("wake"))?,
                })
            }
            "at" => {
                let t = b.get("t").and_then(Value::as_i64);
                let kind = b.get("kind").and_then(Value::as_str).unwrap_or_default();
                let payload = b.get("payload").cloned().unwrap_or(Value::Null);
                match t {
                    Some(t)
                        if (0..=self.duration_ms.saturating_add(60_000)).contains(&t)
                            && is_plain_name(kind, 40)
                            && !kind.starts_with('_')
                            && json_size(&payload) <= lim::MAX_PAYLOAD =>
                    {
                        Ok(Effect::At { t, kind: kind.to_string(), payload })
                    }
                    _ => err(format!(
                        "a timer is {{t: game ms within the game, kind: a plain name not starting with _, payload of at most {} bytes}}",
                        lim::MAX_PAYLOAD
                    )),
                }
            }
            "scoreEvents" => match b.get("who") {
                None | Some(Value::Null) => Ok(Effect::ScoreEvents { who: None }),
                Some(Value::Array(w))
                    if w.iter().all(|a| a.as_str().is_some_and(|a| self.agents.contains(a))) =>
                {
                    Ok(Effect::ScoreEvents {
                        who: Some(w.iter().filter_map(Value::as_str).map(str::to_string).collect()),
                    })
                }
                Some(_) => err("scoreEvents names agents of the game only"),
            },
            "frame" => {
                let actor = match b.get("actor") {
                    None | Some(Value::Null) => "arena".to_string(),
                    a => self.actor(a)?,
                };
                Ok(Effect::Frame { actor, frame: b.get("frame").cloned().unwrap_or(Value::Null) })
            }
            other => err(format!("unknown effect {}", take_chars(other, 20))),
        }
    }

    fn no_effects(&mut self, op: &str, t: i64, args: Value) -> WorldResult<Vec<Effect>> {
        self.call(op, Some(t), args, false).map(|(_, fx)| fx)
    }

    fn fail_with<T>(&mut self, why: String) -> WorldResult<T> {
        self.kill(&why);
        err(why)
    }
}

/// A stream that answers EOF forever: the fallback when a pair cannot be made (resource
/// exhaustion); every call on it is refused as "closed".
fn unreachable_stream() -> UnixStream {
    // Only reached when the process cannot create a socket pair at all; the StreamWorld is
    // already marked dead, so the stream is never read. Retry once more, then give up loudly.
    match UnixStream::pair() {
        Ok((a, _)) => a,
        Err(e) => panic!("no socket pair can be created: {e}"),
    }
}

impl Drop for StreamWorld {
    fn drop(&mut self) {
        let _ = self.writer.shutdown(Shutdown::Both);
    }
}

impl World for StreamWorld {
    fn hello(&mut self, config: &Map<String, Value>) -> WorldResult<WorldInfo> {
        self.agents = config
            .get("agents")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        self.wake_targets = self.agents.clone();
        self.wake_targets.insert("*".into());
        if let Some(Value::Object(t)) = config.get("teams") {
            self.wake_targets.extend(t.keys().cloned());
        }
        self.duration_ms =
            (config.get("durationS").and_then(py_float_of).unwrap_or(600.0) * 1000.0) as i64;
        let (doc, _) =
            self.call("hello", Some(0), json!({"api": WORLD_API, "config": config}), true)?;
        let Value::Object(doc) = doc else {
            return self.fail_with("hello must answer an object".into());
        };
        let text = |k: &str, d: &str, n: usize| -> Option<String> {
            match doc.get(k) {
                None | Some(Value::Null) => Some(d.to_string()),
                Some(Value::String(s)) => Some(take_chars(s, n)),
                Some(_) => None,
            }
        };
        let (Some(name), Some(unit), Some(rules)) =
            (text("name", "", 64), text("unit", "points", 40), text("rules", "", 4000))
        else {
            return self.fail_with("hello: name, unit and rules are text".into());
        };
        let scale = match doc.get("scale") {
            None | Some(Value::Null) => 1,
            Some(v) => match v.as_i64() {
                Some(s) if (1..=1_000_000).contains(&s) => s,
                _ => {
                    return self
                        .fail_with("hello: scale is a whole number from 1 to 1000000".into());
                }
            },
        };
        let defaults = match doc.get("defaults") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(d)) => d.clone(),
            Some(_) => return self.fail_with("hello: defaults is an object".into()),
        };
        let channels = match doc.get("channels") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(c)) => c.clone(),
            Some(_) => return self.fail_with("hello: channels is an object".into()),
        };
        let given = match doc.get("budget") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(b)) => b.clone(),
            Some(_) => return self.fail_with("hello: budget is an object".into()),
        };
        let mut budget = Map::new();
        for (k, d) in default_budget() {
            match given.get(&k) {
                None => budget.insert(k, d),
                Some(v @ Value::Number(_)) => budget.insert(k, v.clone()),
                Some(_) => return self.fail_with(format!("hello: budget.{k} is a number")),
            };
        }
        let mut actions = BTreeMap::new();
        match doc.get("actions") {
            None | Some(Value::Null) => {}
            Some(Value::Object(a)) => {
                if a.len() > 24 {
                    return self.fail_with(format!("hello: at most 24 actions, not {}", a.len()));
                }
                for (k, v) in a {
                    let Value::String(desc) = v else {
                        return self.fail_with("hello: actions is {name: description}".into());
                    };
                    if !is_plain_name(k, 24) || k == "say" {
                        return self.fail_with(format!(
                            "hello: {} is not an action name",
                            take_chars(k, 24)
                        ));
                    }
                    actions.insert(k.clone(), take_chars(desc, 300));
                }
            }
            Some(_) => return self.fail_with("hello: actions is {name: description}".into()),
        }
        Ok(WorldInfo { name, unit, scale, defaults, budget, channels, rules, actions })
    }

    fn setup(&mut self) -> WorldResult<Vec<Effect>> {
        self.no_effects("setup", 0, json!({}))
    }

    fn on_open(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        self.no_effects("open", t, json!({}))
    }

    fn act(
        &mut self,
        t: i64,
        agent: &str,
        action: &str,
        body: &Map<String, Value>,
    ) -> WorldResult<(ActOutcome, Vec<Effect>)> {
        let (r, fx) = self.call(
            "act",
            Some(t),
            json!({"agent": agent, "action": action, "body": body}),
            false,
        )?;
        let outcome = match (r.get("accepted"), r.get("out")) {
            (Some(Value::Bool(true)), None | Some(Value::Null)) => ActOutcome::Accepted(Map::new()),
            (Some(Value::Bool(true)), Some(o @ Value::Object(m)))
                if json_size(o) <= lim::MAX_DATA =>
            {
                ActOutcome::Accepted(m.clone())
            }
            (Some(Value::Bool(false)), None | Some(Value::Null)) => {
                ActOutcome::Refused("refused".into())
            }
            (Some(Value::Bool(false)), Some(Value::String(why))) => {
                ActOutcome::Refused(take_chars(why, 300))
            }
            _ => {
                return self.fail_with(format!(
                    "act must answer {{accepted: true, out: an object of at most {} bytes}} or {{accepted: false, out: a reason}}",
                    lim::MAX_DATA
                ));
            }
        };
        Ok((outcome, fx))
    }

    fn on_timer(&mut self, t: i64, kind: &str, payload: &Value) -> WorldResult<Vec<Effect>> {
        self.no_effects("timer", t, json!({"kind": kind, "payload": payload}))
    }

    fn view(&mut self, t: i64, agent: &str) -> WorldResult<Map<String, Value>> {
        let (r, _) = self.call("view", Some(t), json!({"agent": agent}), true)?;
        match r {
            Value::Object(m) if json_size(&Value::Object(m.clone())) <= lim::MAX_VIEW => Ok(m),
            _ => self.fail_with(format!(
                "view must answer an object of at most {} bytes",
                lim::MAX_VIEW
            )),
        }
    }

    fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>> {
        let (r, _) = self.call("scores", None, json!({}), true)?;
        let Value::Object(m) = r else {
            return self.fail_with("scores must answer {agent: whole number}".into());
        };
        let mut out = BTreeMap::new();
        for (a, v) in m {
            match v.as_i64() {
                Some(s)
                    if self.agents.contains(&a) &&
                        (-999_999_999_999_999..=999_999_999_999_999).contains(&s) =>
                {
                    out.insert(a, s);
                }
                _ => return self.fail_with("scores must answer {agent: whole number}".into()),
            }
        }
        Ok(out)
    }

    fn settle(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        self.no_effects("settle", t, json!({}))
    }

    fn close(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        self.no_effects("close", t, json!({}))
    }

    fn final_state(&mut self) -> WorldResult<Value> {
        let (r, _) = self.call("final", None, json!({}), true)?;
        match r {
            Value::Object(_) if json_size(&r) <= lim::MAX_FINAL => Ok(r),
            _ => self.fail_with(format!(
                "final must answer an object of at most {} bytes",
                lim::MAX_FINAL
            )),
        }
    }

    fn stub(
        &mut self,
        t: i64,
        agent: &str,
        view: &Map<String, Value>,
        policy: &str,
    ) -> WorldResult<Option<Value>> {
        let (r, _) = self.call(
            "stub",
            Some(t),
            json!({"agent": agent, "view": view, "policy": policy}),
            true,
        )?;
        match r {
            Value::Null => Ok(None),
            Value::Object(_) if json_size(&r) <= MAX_STUB => Ok(Some(r)),
            _ => self.fail_with(format!(
                "stub must answer an action body of at most {MAX_STUB} bytes, or null"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_stream_is_a_world_fault_not_a_panic() {
        let (a, b) = UnixStream::pair().unwrap();
        drop(b);
        let mut w =
            StreamWorld::with_deadlines(a, Duration::from_millis(200), Duration::from_millis(200));
        let e = w.hello(&Map::new()).unwrap_err();
        assert!(
            e.0.contains("closed") || e.0.contains("not reading") || e.0.contains("unusable"),
            "{e}"
        );
        let e = w.scores().unwrap_err();
        assert!(e.0.contains("closed"), "{e}");
    }

    #[test]
    fn a_silent_peer_hits_the_deadline() {
        let (a, _b) = UnixStream::pair().unwrap();
        let mut w =
            StreamWorld::with_deadlines(a, Duration::from_millis(50), Duration::from_millis(50));
        let e = w.scores().unwrap_err();
        assert!(e.0.contains("longer than 50 ms"), "{e}");
    }

    #[test]
    fn outcomes_become_record_verdicts() {
        let m = ReplayOutcome::Matched { inputs: 3, events: 9 };
        let v = m.record_verdict();
        assert!(v.matched && v.inputs == 3 && v.events == 9 && v.first_mismatch.is_none());
        let fm = FirstMismatch { index: 1, what: "event".into(), expected: None, got: None };
        let v = ReplayOutcome::Mismatch(fm.clone()).record_verdict();
        assert!(!v.matched && v.first_mismatch == Some(fm));
    }
}
