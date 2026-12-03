//! The run directory as the Witness writes it (`openswarm-run/1`): `inputs.jsonl`, `events.jsonl`
//! and `world-transcript.jsonl` appended one canonical line at a time with one fsync per line (an
//! `events` batch: its lines in one write and one fsync), the acknowledgment computed over exactly
//! the bytes fsynced; `config.json`, `final.json`,
//! `checkpoints/barrier-*.json`, `replay.json` and `world-verdict.json` published atomically
//! through the parent directory's verified descriptor (`openswarm_record::publish::publish`).
//!
//! Lines are canonical JSON (`openswarm_proto::canonical`: sorted keys, no spaces, Python number
//! and string forms) followed by one LF, which is the form the lab's fixtures use and the form
//! `openswarm_world::access::WitnessJournal` digests when it checks an input acknowledgment. The
//! development `FileInputLog` writes serde field order instead; the strict readers accept both.

use std::{
    fs::File,
    io::Write as _,
    os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use openswarm_proto::{canonical, Event, Input};
use openswarm_record::{files, publish, safe, RecordError};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::{
    proto::FrozenHead, sha256_prefixed, Ack, Counts, EventAck, Journal, PinnedConfig, Sealed,
    TranscriptEntry, Verdict, WitnessError,
};

/// Where completed barriers are published.
pub const CHECKPOINTS: &str = "checkpoints";
/// The whole record may not exceed the replay reader's evidence budget: the three logs at their
/// committed length plus every completed barrier charged twice its canonical line (the published
/// file and its `.pending` copy both exist while the publication lasts). The check and the charge
/// use the same amount, so a barrier is refused exactly when it would take the record past this.
pub const MAX_RECORD_BYTES: u64 = safe::MAX_EVIDENCE_BYTES;
/// Most completed barriers in one run (C13's historical checkpoint cap, `openswarm-recovery`
/// `Limits::checkpoints`, 1,024).
pub const MAX_BARRIERS: u64 = 1024;

/// One append-only record file: its descriptor, running digest and committed length.
struct Log {
    path: PathBuf,
    file: File,
    hash: Sha256,
    len: u64,
    lines: u64,
}

impl Log {
    fn create(path: PathBuf) -> Result<Self, WitnessError> {
        let file = publish::create_new(&path, 0o644)?;
        Ok(Self { path, file, hash: Sha256::new(), len: 0, lines: 0 })
    }

    /// Write one line and fsync it; the line is committed only when this returns `Ok`.
    fn append(&mut self, line: &[u8]) -> Result<(), WitnessError> {
        let durability = |op: &'static str, source: std::io::Error| {
            WitnessError::Storage(RecordError::Durability { path: self.path.clone(), op, source })
        };
        self.file.write_all(line).map_err(|e| durability("write", e))?;
        self.file.sync_all().map_err(|e| durability("fsync", e))?;
        self.hash.update(line);
        self.len += line.len() as u64;
        self.lines += 1;
        Ok(())
    }

    /// Write several lines in one write and fsync them once; all are committed only when this
    /// returns `Ok`, none counted otherwise.
    fn append_all(&mut self, lines: &[Vec<u8>]) -> Result<(), WitnessError> {
        let durability = |op: &'static str, source: std::io::Error| {
            WitnessError::Storage(RecordError::Durability { path: self.path.clone(), op, source })
        };
        self.file.write_all(&lines.concat()).map_err(|e| durability("write", e))?;
        self.file.sync_all().map_err(|e| durability("fsync", e))?;
        for line in lines {
            self.hash.update(line);
            self.len += line.len() as u64;
            self.lines += 1;
        }
        Ok(())
    }

    fn digest(&self) -> String {
        format!("sha256:{}", hex::encode(self.hash.clone().finalize()))
    }

    fn sync(&self) -> Result<(), WitnessError> {
        self.file.sync_all().map_err(|source| {
            WitnessError::Storage(RecordError::Durability {
                path: self.path.clone(),
                op: "fsync",
                source,
            })
        })
    }
}

/// The file-backed [`Journal`] over one run directory.
pub struct RunJournal {
    run: PathBuf,
    inputs: Log,
    events: Log,
    transcript: Log,
    barriers: u64,
    barrier_bytes: u64,
    max_barriers: u64,
    max_record_bytes: u64,
    sealed: Option<Sealed>,
    final_bytes: Option<Vec<u8>>,
    /// The run's `public/world/actions.jsonl` (LIVE_API N3), written at the seal from
    /// `inputs.jsonl`; `None` publishes nothing.
    public_actions: Option<PathBuf>,
}

pub(crate) fn canonical_line<T: serde::Serialize>(v: &T) -> Result<Vec<u8>, WitnessError> {
    let value = serde_json::to_value(v).map_err(|e| WitnessError::frame(format!("encode: {e}")))?;
    let mut line = canonical(&value).into_bytes();
    line.push(b'\n');
    Ok(line)
}

impl RunJournal {
    /// Create the record in `run` (an existing, empty-of-record-files directory reached without
    /// symlinks): `config.json` from `config`, then the three logs, and fsync the directory.
    pub fn create(run: &Path, config: &PinnedConfig) -> Result<Self, WitnessError> {
        publish::publish(&run.join(files::CONFIG), &config.config_json_bytes())?;
        let inputs = Log::create(run.join(files::INPUTS))?;
        let events = Log::create(run.join(files::EVENTS))?;
        let transcript = Log::create(run.join(crate::TRANSCRIPT))?;
        let checkpoints = run.join(CHECKPOINTS);
        std::fs::DirBuilder::new().mode(0o755).create(&checkpoints).map_err(|source| {
            WitnessError::Storage(RecordError::Durability {
                path: checkpoints.clone(),
                op: "create",
                source,
            })
        })?;
        publish::sync_dir(run)?;
        Ok(Self {
            run: run.to_path_buf(),
            inputs,
            events,
            transcript,
            barriers: 0,
            barrier_bytes: 0,
            max_barriers: MAX_BARRIERS,
            max_record_bytes: MAX_RECORD_BYTES,
            sealed: None,
            final_bytes: None,
            public_actions: None,
        })
    }

    /// Publish the inputs without their bodies to `path` at the seal (LIVE_API N3): a regular file
    /// registration pre-created for this uid, written whole after `final.json`. Best effort: a
    /// failure is logged and never fails the seal (the journal is the record; the projection is for
    /// the collector).
    pub fn with_public_actions(mut self, path: Option<PathBuf>) -> Self {
        self.public_actions = path;
        self
    }

    /// Every input of the sealed `inputs.jsonl` without its body, one line each: `{k, seq, t}`,
    /// plus `agent`, `a` (the verb) and `req` on an act and `why` on a close. The record is read
    /// through the same no-follow bounded open as the observer's pages.
    fn publish_actions(&self, path: &Path) -> Result<(), String> {
        use std::io::{BufRead as _, Write as _};
        let reader = safe::open(&self.inputs.path, MAX_RECORD_BYTES).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for line in std::io::BufReader::new(reader).lines() {
            let line = line.map_err(|e| e.to_string())?;
            let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            let mut o = serde_json::Map::new();
            for k in ["k", "seq", "t", "agent", "req", "why"] {
                if let Some(x) = v.get(k) {
                    o.insert(k.into(), x.clone());
                }
            }
            if let Some(a) = v.get("body").and_then(|b| b.get("a")) {
                o.insert("a".into(), a.clone());
            }
            // canonical: keys sorted, one spelling whatever the writer's map order
            out.extend_from_slice(canonical(&Value::Object(o)).as_bytes());
            out.push(b'\n');
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        let m = f.metadata().map_err(|e| e.to_string())?;
        if !m.is_file() || m.uid() != rustix::process::geteuid().as_raw() || m.nlink() != 1 {
            return Err(format!("{} is not a regular file of this uid", path.display()));
        }
        f.write_all(&out).and_then(|()| f.flush()).map_err(|e| e.to_string())
    }

    /// A smaller barrier cap (tests).
    pub fn with_max_barriers(mut self, max: u64) -> Self {
        self.max_barriers = max;
        self
    }

    /// Bytes charged against [`MAX_RECORD_BYTES`] so far.
    pub fn budget_used(&self) -> u64 {
        self.inputs.len + self.events.len + self.transcript.len + self.barrier_bytes
    }

    fn open(&self) -> Result<(), WitnessError> {
        if self.sealed.is_some() {
            return Err(WitnessError::refused("append", "the record is sealed"));
        }
        Ok(())
    }

    fn within_budget(&self, more: usize) -> Result<(), WitnessError> {
        let total = self.budget_used().saturating_add(more as u64);
        if total > self.max_record_bytes {
            return Err(WitnessError::refused(
                "append",
                format!("the record would exceed {} bytes", self.max_record_bytes),
            ));
        }
        Ok(())
    }
}

use std::os::unix::fs::DirBuilderExt as _;

impl Journal for RunJournal {
    fn run_dir(&self) -> &Path {
        &self.run
    }

    fn append_input(&mut self, input: &Input) -> Result<Ack, WitnessError> {
        self.open()?;
        let expected = self.inputs.lines + 1;
        if input.seq != expected {
            return Err(WitnessError::OutOfOrder { kind: "seq", expected, got: input.seq });
        }
        let line = canonical_line(input)?;
        self.within_budget(line.len())?;
        self.inputs.append(&line)?;
        Ok(Ack { seq: input.seq, digest: sha256_prefixed(&line) })
    }

    fn append_event(&mut self, event: &Event) -> Result<EventAck, WitnessError> {
        self.open()?;
        let expected = self.events.lines + 1;
        if event.n != expected {
            return Err(WitnessError::OutOfOrder { kind: "n", expected, got: event.n });
        }
        let line = canonical_line(event)?;
        self.within_budget(line.len())?;
        self.events.append(&line)?;
        Ok(EventAck { n: event.n, event_sha256: sha256_prefixed(&line) })
    }

    fn append_events(&mut self, events: &[Event]) -> Result<EventAck, WitnessError> {
        self.open()?;
        let mut lines = Vec::with_capacity(events.len());
        let mut expected = self.events.lines + 1;
        for event in events {
            if event.n != expected {
                return Err(WitnessError::OutOfOrder { kind: "n", expected, got: event.n });
            }
            lines.push(canonical_line(event)?);
            expected += 1;
        }
        let Some(last) = events.last() else {
            return Err(WitnessError::refused("events", "no events"));
        };
        self.within_budget(lines.iter().map(Vec::len).sum())?;
        self.events.append_all(&lines)?;
        Ok(EventAck { n: last.n, event_sha256: sha256_prefixed(&lines.concat()) })
    }

    fn append_transcript(&mut self, entry: &TranscriptEntry) -> Result<(), WitnessError> {
        self.open()?;
        let expected = self.transcript.lines + 1;
        if entry.call != expected {
            return Err(WitnessError::OutOfOrder { kind: "call", expected, got: entry.call });
        }
        let line = canonical_line(entry)?;
        self.within_budget(line.len())?;
        self.transcript.append(&line)
    }

    fn append_barrier(&mut self, head: &FrozenHead) -> Result<(), WitnessError> {
        let n = self.barriers + 1;
        if n > self.max_barriers {
            return Err(WitnessError::refused(
                "checkpoint_complete",
                format!("more than {} barriers in one run", self.max_barriers),
            ));
        }
        let bytes = canonical_line(head)?;
        // charged twice (the published file and its pending copy, [`MAX_RECORD_BYTES`]): the
        // amount checked is the amount charged
        let charge = bytes.len() * 2;
        self.within_budget(charge)?;
        publish::publish(&self.run.join(CHECKPOINTS).join(format!("barrier-{n:06}.json")), &bytes)?;
        self.barriers = n;
        self.barrier_bytes += charge as u64;
        Ok(())
    }

    fn seal(&mut self, final_document: &Value, close_reason: &str) -> Result<Sealed, WitnessError> {
        if let Some(s) = &self.sealed {
            return Ok(s.clone());
        }
        let Value::Object(_) = final_document else {
            return Err(WitnessError::refused("seal", "final is an object"));
        };
        if final_document.get("state").and_then(Value::as_str) != Some("closed") {
            return Err(WitnessError::refused("seal", "final.state is not \"closed\""));
        }
        if final_document.get("closeReason").and_then(Value::as_str) != Some(close_reason) {
            return Err(WitnessError::refused(
                "seal",
                "final.closeReason differs from close_reason",
            ));
        }
        let bytes = canonical_line(final_document)?;
        if bytes.len() as u64 > openswarm_record::replay::MAX_FINAL {
            return Err(WitnessError::refused("seal", "final exceeds its byte bound"));
        }
        self.inputs.sync()?;
        self.events.sync()?;
        self.transcript.sync()?;
        publish::publish(&self.run.join(files::FINAL), &bytes)?;
        if let Some(path) = &self.public_actions &&
            let Err(e) = self.publish_actions(path)
        {
            tracing::warn!(path = %path.display(), error = %e, "public actions not published; the seal stands");
        }
        let sealed = Sealed {
            inputs: self.inputs.lines,
            events: self.events.lines,
            calls: self.transcript.lines,
            inputs_sha256: self.inputs.digest(),
            events_sha256: self.events.digest(),
            final_sha256: sha256_prefixed(&bytes),
        };
        self.final_bytes = Some(bytes);
        self.sealed = Some(sealed.clone());
        Ok(sealed)
    }

    fn publish_verdict(
        &mut self,
        verdict: &Verdict,
        replay: &openswarm_record::replay::Verdict,
    ) -> Result<(), WitnessError> {
        if self.sealed.is_none() {
            return Err(WitnessError::refused("verdict", "the record is not sealed"));
        }
        let mut replay_text = serde_json::to_vec_pretty(replay)
            .map_err(|e| WitnessError::frame(format!("encode replay.json: {e}")))?;
        replay_text.push(b'\n');
        publish::publish(&self.run.join(files::REPLAY), &replay_text)?;
        publish::publish(&self.run.join(crate::VERDICT), &canonical_line(verdict)?)?;
        Ok(())
    }

    fn counts(&self) -> Counts {
        Counts {
            inputs: self.inputs.lines,
            events: self.events.lines,
            calls: self.transcript.lines,
            barriers: self.barriers,
        }
    }

    fn committed(&self, inputs: bool, offset: u64, max: usize) -> Result<Vec<u8>, WitnessError> {
        let log = if inputs { &self.inputs } else { &self.events };
        if offset > log.len {
            return Err(WitnessError::refused(
                "page",
                format!("offset {offset} is past the {} committed bytes", log.len),
            ));
        }
        let end = log.len.min(offset.saturating_add(max as u64));
        let mut buf = vec![0u8; (end - offset) as usize];
        if !buf.is_empty() {
            // the append descriptor is write-only: read through a fresh no-follow regular-file open
            let reader = safe::open(&log.path, MAX_RECORD_BYTES)?;
            reader.read_exact_at(&mut buf, offset).map_err(|source| {
                WitnessError::Storage(RecordError::Durability {
                    path: log.path.clone(),
                    op: "read",
                    source,
                })
            })?;
        }
        // cut at the last complete frame
        match buf.iter().rposition(|b| *b == b'\n') {
            Some(i) => buf.truncate(i + 1),
            None if end < log.len => {
                return Err(WitnessError::refused("page", "max_bytes is below the next frame"));
            }
            None => {}
        }
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openswarm_world::{
        access::{WitnessInputLog, WitnessJournal},
        InputLog as _,
    };
    use serde_json::json;

    fn dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("osw-witness-journal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn pinned() -> PinnedConfig {
        PinnedConfig::new("0".repeat(64), json!({"agents": 2, "durationS": 10, "task": "echo"}))
            .unwrap()
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/lab-market-8")
                .join(name),
        )
        .unwrap()
    }

    #[test]
    fn the_lab_fixture_round_trips_byte_for_byte_with_exact_acks() {
        let d = dir("fixture");
        let mut j = RunJournal::create(&d, &pinned()).unwrap();
        let raw_inputs = fixture("inputs.jsonl");
        let raw_events = fixture("events.jsonl");
        let inputs = openswarm_record::strict::inputs(&raw_inputs).unwrap();
        let events = openswarm_record::strict::events(&raw_events, inputs.len() as u64).unwrap();
        for i in &inputs {
            let ack = j.append_input(i).unwrap();
            assert_eq!(ack.seq, i.seq);
        }
        for e in &events {
            let ack = j.append_event(e).unwrap();
            assert_eq!(ack.n, e.n);
        }
        assert_eq!(std::fs::read(d.join("inputs.jsonl")).unwrap(), raw_inputs);
        assert_eq!(std::fs::read(d.join("events.jsonl")).unwrap(), raw_events);
        assert_eq!(j.counts(), Counts { inputs: 125, events: 296, calls: 0, barriers: 0 });
        // the observer's page cuts at a frame boundary and never passes the committed end
        let page = j.committed(true, 0, 100).unwrap();
        assert!(page.ends_with(b"\n") && page.len() <= 100 && raw_inputs.starts_with(&page));
        assert!(j.committed(true, raw_inputs.len() as u64 + 1, 10).is_err());
        assert!(j.committed(true, 0, 3).unwrap_err().to_string().contains("below the next frame"));
        // config.json declares the format and keeps the pinned config
        let cfg: Value =
            serde_json::from_slice(&std::fs::read(d.join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["recordFormat"]["version"], 1);
        assert_eq!(cfg["agents"], 2);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn acks_are_what_the_world_journal_expects_and_order_is_exact() {
        struct Direct(RunJournal);
        impl WitnessInputLog for Direct {
            fn append_acknowledged(
                &mut self,
                input: &Input,
            ) -> Result<Ack, openswarm_world::access::WitnessError> {
                self.0.append_input(input).map_err(|e| {
                    openswarm_world::access::WitnessError::Storage { reason: e.to_string() }
                })
            }
        }
        let d = dir("acks");
        let j = RunJournal::create(&d, &pinned()).unwrap();
        let mut wj = WitnessJournal::new(Box::new(Direct(j)));
        let open = Input {
            seq: 1,
            t: 1000,
            k: "open".into(),
            agent: None,
            body: None,
            why: None,
            req: None,
        };
        let act = Input {
            seq: 2,
            t: 1002,
            k: "act".into(),
            agent: Some("agent-1".into()),
            body: Some(json!({"a": "ping", "x": 1.5, "s": "é"})),
            why: None,
            req: None,
        };
        wj.append(&open).unwrap();
        wj.append(&act).unwrap();
        // the same input again: out of order, and the world journal is then closed
        let e = wj.append(&act).unwrap_err();
        assert!(e.to_string().contains("out of order: expected 3, got 2"), "{e}");
        assert!(wj
            .append(&open)
            .unwrap_err()
            .to_string()
            .contains("closed after an earlier failure"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn barriers_charge_the_record_budget() {
        let d = dir("barrier-budget");
        let mut j = RunJournal::create(&d, &pinned()).unwrap();
        let before = j.budget_used();
        let head = crate::proto::FrozenHead {
            head: crate::proto::Head {
                schema: "openswarm.replica-head.v1".into(),
                record_format: openswarm_record::format::RecordFormat::current(),
                source_id: "e".repeat(64),
                spec_sha256: "1".repeat(64),
                config_sha256: "2".repeat(64),
                world_sha256: "3".repeat(64),
                through_t: 0,
                inputs: crate::proto::Extent { bytes: 0, count: 0, sha256: crate::sha256_hex(b"") },
                events: crate::proto::Extent { bytes: 0, count: 0, sha256: crate::sha256_hex(b"") },
                materialized_sha256: "4".repeat(64),
            },
            materialized: crate::proto::Projection {
                state: "waiting".into(),
                seq: 0,
                cursor: 0,
                now: 0,
                opened: None,
                next_timer: None,
                final_document: None,
            },
        };
        j.append_barrier(&head).unwrap();
        let line = canonical_line(&head).unwrap();
        assert_eq!(j.budget_used(), before + 2 * line.len() as u64);
        assert_eq!(j.counts().barriers, 1);
        let mut capped =
            RunJournal::create(&dir("barrier-cap0"), &pinned()).unwrap().with_max_barriers(0);
        assert!(capped
            .append_barrier(&head)
            .unwrap_err()
            .to_string()
            .contains("more than 0 barriers"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn frozen(through_t: i64) -> crate::proto::FrozenHead {
        crate::proto::FrozenHead {
            head: crate::proto::Head {
                schema: "openswarm.replica-head.v1".into(),
                record_format: openswarm_record::format::RecordFormat::current(),
                source_id: "e".repeat(64),
                spec_sha256: "1".repeat(64),
                config_sha256: "2".repeat(64),
                world_sha256: "3".repeat(64),
                through_t,
                inputs: crate::proto::Extent { bytes: 0, count: 0, sha256: crate::sha256_hex(b"") },
                events: crate::proto::Extent { bytes: 0, count: 0, sha256: crate::sha256_hex(b"") },
                materialized_sha256: "4".repeat(64),
            },
            materialized: crate::proto::Projection {
                state: "waiting".into(),
                seq: 0,
                cursor: 0,
                now: 0,
                opened: None,
                next_timer: None,
                final_document: None,
            },
        }
    }

    #[test]
    fn a_barrier_is_refused_exactly_past_the_record_budget_at_twice_its_line() {
        let head = frozen(0);
        let line = canonical_line(&head).unwrap().len() as u64;
        // exactly at the boundary: used + 2 x line == budget is accepted and charged 2 x line
        let d = dir("barrier-edge-ok");
        let mut j = RunJournal::create(&d, &pinned()).unwrap();
        j.max_record_bytes = j.budget_used() + 2 * line;
        j.append_barrier(&head).unwrap();
        assert_eq!(j.budget_used(), j.max_record_bytes, "the charge is what was checked");
        // the record is now full: the next barrier (same length) is refused, nothing published
        let next = frozen(1);
        assert_eq!(canonical_line(&next).unwrap().len() as u64, line);
        let e = j.append_barrier(&next).unwrap_err().to_string();
        assert!(e.contains(&format!("would exceed {} bytes", j.max_record_bytes)), "{e}");
        assert_eq!(j.counts().barriers, 1);
        assert_eq!(std::fs::read_dir(d.join(CHECKPOINTS)).unwrap().count(), 1);
        // one byte short of twice the line: refused, although the line alone would fit
        let d2 = dir("barrier-edge-short");
        let mut j = RunJournal::create(&d2, &pinned()).unwrap();
        j.max_record_bytes = j.budget_used() + 2 * line - 1;
        let e = j.append_barrier(&head).unwrap_err().to_string();
        assert!(e.contains("would exceed"), "{e}");
        assert_eq!(j.counts().barriers, 0);
        assert_eq!(std::fs::read_dir(d2.join(CHECKPOINTS)).unwrap().count(), 0);
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();
    }

    #[test]
    fn seal_publishes_final_and_refuses_later_appends() {
        let d = dir("seal");
        let mut j = RunJournal::create(&d, &pinned()).unwrap();
        let open =
            Input { seq: 1, t: 0, k: "open".into(), agent: None, body: None, why: None, req: None };
        j.append_input(&open).unwrap();
        j.append_transcript(&TranscriptEntry {
            call: 1,
            seq: 0,
            op: "hello".into(),
            request_sha256: "a".repeat(64),
            answer_sha256: "b".repeat(64),
            effects_sha256: "c".repeat(64),
            effects: 0,
        })
        .unwrap();
        assert!(matches!(
            j.append_transcript(&TranscriptEntry {
                call: 3,
                seq: 0,
                op: "x".into(),
                request_sha256: String::new(),
                answer_sha256: String::new(),
                effects_sha256: String::new(),
                effects: 0
            }),
            Err(WitnessError::OutOfOrder { kind: "call", expected: 2, got: 3 })
        ));
        let fin = json!({"state": "closed", "closeReason": "done", "inputs": 1, "events": 0});
        assert!(j.seal(&fin, "other").is_err());
        let s = j.seal(&fin, "done").unwrap();
        assert_eq!((s.inputs, s.events, s.calls), (1, 0, 1));
        assert_eq!(s.final_sha256, sha256_prefixed(&std::fs::read(d.join("final.json")).unwrap()));
        assert_eq!(j.seal(&fin, "done").unwrap(), s, "seal is idempotent");
        assert!(j.append_input(&open).unwrap_err().to_string().contains("sealed"));
        let v = openswarm_record::publish::final_state(&d).unwrap();
        assert_eq!(v["closeReason"], "done");
        // the second create in the same directory refuses: a record is written by one Witness
        assert!(RunJournal::create(&d, &pinned()).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The seal publishes every input without its body to the pre-created actions file (LIVE_API
    /// N3); an actions file that cannot be written leaves the seal standing.
    #[test]
    fn the_seal_publishes_actions_without_bodies() {
        let d = dir("actions");
        let public = d.join("public-actions.jsonl");
        std::fs::write(&public, b"").unwrap();
        let mut j =
            RunJournal::create(&d, &pinned()).unwrap().with_public_actions(Some(public.clone()));
        j.append_input(&Input {
            seq: 1,
            t: 1000,
            k: "open".into(),
            agent: None,
            body: None,
            why: None,
            req: None,
        })
        .unwrap();
        j.append_input(&Input {
            seq: 2,
            t: 1500,
            k: "act".into(),
            agent: Some("agent-1".into()),
            body: Some(json!({"a": "say", "text": "secret words"})),
            why: None,
            req: Some("agent-1-4".into()),
        })
        .unwrap();
        j.append_input(&Input {
            seq: 3,
            t: 2000,
            k: "close".into(),
            agent: None,
            body: None,
            why: Some("done".into()),
            req: None,
        })
        .unwrap();
        let fin = json!({"state": "closed", "closeReason": "done", "inputs": 3, "events": 0});
        j.seal(&fin, "done").unwrap();
        let text = std::fs::read_to_string(&public).unwrap();
        assert_eq!(
            text,
            "{\"k\":\"open\",\"seq\":1,\"t\":1000}\n\
             {\"a\":\"say\",\"agent\":\"agent-1\",\"k\":\"act\",\"req\":\"agent-1-4\",\"seq\":2,\"t\":1500}\n\
             {\"k\":\"close\",\"seq\":3,\"t\":2000,\"why\":\"done\"}\n"
        );
        assert!(!text.contains("secret words"));
        std::fs::remove_dir_all(&d).unwrap();
        // a missing actions file: logged, the seal stands
        let d = dir("actions-missing");
        let mut j = RunJournal::create(&d, &pinned())
            .unwrap()
            .with_public_actions(Some(d.join("nowhere/actions.jsonl")));
        let fin = json!({"state": "closed", "closeReason": "done", "inputs": 0, "events": 0});
        assert!(j.seal(&fin, "done").is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
