use super::*;

use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{symlink, PermissionsExt},
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

use openswarm_engine::{EchoWorld, Engine, Recorder, State, World};
use openswarm_record::format::RecordFormat;
use serde_json::json;

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..").canonicalize().unwrap();
        let path = root.join(".runs/c13-tests").join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> PathBuf {
        self.0.join("replica")
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn context(cancelled: &AtomicBool) -> Context<'_> {
    Context { deadline: Instant::now() + Duration::from_secs(30), cancelled }
}
fn fresh(_: &Context<'_>) -> Result<Box<dyn World>, Error> {
    Ok(Box::new(EchoWorld::new()))
}
fn config() -> Vec<u8> {
    canonical_bytes(&json!({"task":"echo", "agents":2,"durationS":60,"seed":"recovery-test"}))
        .unwrap()
}
fn pins(config: &[u8]) -> Pins {
    Pins {
        source_id: digest(b"registered-source"),
        spec_sha256: digest(b"registered-spec"),
        config_sha256: digest(config),
        world_sha256: digest(b"trusted-echo-source"),
    }
}
#[derive(Clone)]
struct Source {
    frozen: FrozenHead,
    inputs: Vec<u8>,
    events: Vec<u8>,
    heads: usize,
    pages: usize,
    lose: bool,
    bad_page: bool,
}
impl CommittedSource for Source {
    fn head(&mut self, _: &Context<'_>) -> Result<FrozenHead, Error> {
        self.heads += 1;
        if self.lose {
            return Err(Error::Source);
        }
        Ok(self.frozen.clone())
    }
    fn page(&mut self, r: &PageRequest, _: &Context<'_>) -> Result<Page, Error> {
        self.pages += 1;
        let raw = match r.stream {
            Stream::Inputs => &self.inputs,
            Stream::Events => &self.events,
        };
        let extent = match r.stream {
            Stream::Inputs => &self.frozen.head.inputs,
            Stream::Events => &self.frozen.head.events,
        };
        let start = r.offset as usize;
        let end = (start + r.max_bytes as usize).min(extent.bytes as usize);
        let slice = &raw[start..end];
        let len = slice.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
        if len == 0 {
            return Err(Error::Bounds);
        }
        Ok(Page {
            source_id: r.source_id.clone(),
            head_sha256: r.head_sha256.clone(),
            stream: r.stream,
            offset: r.offset,
            next: r.offset + len as u64 + u64::from(self.bad_page),
            data: slice[..len].to_vec(),
        })
    }
}
fn snapshot(engine: &mut Engine, recorder: &Recorder, t: i64, pins: &Pins) -> Source {
    let inputs: Vec<u8> =
        recorder.inputs().iter().flat_map(|i| canonical_bytes(i).unwrap()).collect();
    let events: Vec<u8> =
        recorder.events().iter().flat_map(|e| canonical_bytes(e).unwrap()).collect();
    let fin = (engine.state() == State::Closed).then(|| engine.final_state());
    let materialized = Projection {
        state: engine.state().as_str().into(),
        seq: engine.seq(),
        cursor: engine.cursor(),
        now: engine.now(),
        opened: engine.opened(),
        next_timer: engine.next_timer(),
        final_document: fin,
    };
    let head = Head {
        schema: "openswarm.replica-head.v1".into(),
        record_format: RecordFormat::current(),
        source_id: pins.source_id.clone(),
        spec_sha256: pins.spec_sha256.clone(),
        config_sha256: pins.config_sha256.clone(),
        world_sha256: pins.world_sha256.clone(),
        through_t: t,
        inputs: Extent::from_bytes(&inputs),
        events: Extent::from_bytes(&events),
        materialized_sha256: digest(&canonical_bytes(&materialized).unwrap()),
    };
    Source {
        frozen: FrozenHead { head, materialized },
        inputs,
        events,
        heads: 0,
        pages: 0,
        lose: false,
        bad_page: false,
    }
}
fn sources() -> Vec<Source> {
    let raw = config();
    let cfg: Value = serde_json::from_slice(&raw).unwrap();
    let pins = pins(&raw);
    let rec = Recorder::new();
    let mut engine = Engine::new(&cfg, Box::new(EchoWorld::new()), rec.sinks()).unwrap();
    let mut out = vec![snapshot(&mut engine, &rec, 0, &pins)];
    engine.open(1_000);
    out.push(snapshot(&mut engine, &rec, 1_000, &pins));
    // an accepted act under the edge's request id, a legacy act without one, a refused act under
    // one: the restored replica must apply each as recorded (SPEC §3.2)
    engine.act_for(1_100, "agent-1", &json!({"a":"ping","x":1}), Some("agent-1-4"));
    out.push(snapshot(&mut engine, &rec, 1_100, &pins));
    engine.advance(1_300);
    out.push(snapshot(&mut engine, &rec, 1_300, &pins));
    engine.act(1_400, "agent-2", &json!({"a":"ping","x":2}));
    engine.act_for(1_450, "agent-2", &json!({"a":"nope"}), Some("agent-2-8"));
    engine.close(1_500, "done");
    out.push(snapshot(&mut engine, &rec, 1_500, &pins));
    out
}
fn create(s: &Scratch) -> Replica {
    Replica::create(&s.path(), pins(&config()), &config(), Limits::default()).unwrap()
}
fn restore(s: &Scratch, ctx: &Context<'_>) -> Result<Replica, Error> {
    Replica::restore(&s.path(), pins(&config()), &config(), Limits::default(), &mut fresh, ctx)
}
fn baseline(s: &Scratch, ctx: &Context<'_>) -> Replica {
    let mut r = create(s);
    r.sync(&mut sources()[1], &mut fresh, ctx).unwrap();
    r
}

#[test]
fn restart_and_repeated_heads_never_duplicate_actions_or_checkpoints() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut source = sources()[2].clone();
    let mut r = create(&s);
    let first = r.sync(&mut source, &mut fresh, &ctx).unwrap();
    assert_eq!(source.heads, 1);
    assert_eq!(source.pages, 2);
    assert_eq!(r.sync(&mut source, &mut fresh, &ctx).unwrap(), first);
    assert_eq!(source.pages, 2);
    drop(r);
    let mut r = restore(&s, &ctx).unwrap();
    assert_eq!(r.checkpoint(), Some(&first));
    let last = r.sync(&mut sources()[4], &mut fresh, &ctx).unwrap();
    assert_eq!(last.generation, 2);
    assert_eq!(last.head.inputs.count, 5);
    assert_eq!(last.materialized.final_document.as_ref().unwrap()["scores"]["agent-1"], json!(1));
    assert_eq!(last.materialized.final_document.as_ref().unwrap()["scores"]["agent-2"], json!(1));
}

#[test]
fn timer_only_head_advances_without_new_input_or_world_read_projection() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut r = create(&s);
    let a = r.sync(&mut sources()[2], &mut fresh, &ctx).unwrap();
    let b = r.sync(&mut sources()[3], &mut fresh, &ctx).unwrap();
    assert_eq!(a.head.inputs, b.head.inputs);
    assert_ne!(a.head.sha256().unwrap(), b.head.sha256().unwrap());
    assert_eq!(b.materialized.now, 300);
    assert!(b.materialized.final_document.is_none());
}

fn crash(boundary: Boundary, expected_generation: u64) {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut r = baseline(&s, &ctx);
    r.fail_at = Some(boundary);
    let error = r.sync(&mut sources()[4], &mut fresh, &ctx).unwrap_err();
    if matches!(boundary, Boundary::Rename | Boundary::Directory) {
        assert!(matches!(error, Error::UncertainPublication));
    } else {
        assert!(matches!(error, Error::Durability { .. }));
    }
    assert!(r.poisoned());
    assert!(matches!(r.sync(&mut sources()[4], &mut fresh, &ctx), Err(Error::Poisoned)));
    drop(r);
    let mut r = restore(&s, &ctx).unwrap();
    assert_eq!(r.checkpoint().unwrap().generation, expected_generation);
    let cp = r.sync(&mut sources()[4], &mut fresh, &ctx).unwrap();
    assert_eq!(cp.generation, 2);
    assert_eq!(r.sync(&mut sources()[4], &mut fresh, &ctx).unwrap(), cp);
}
#[test]
fn partial_append_restores_committed_prefix() {
    crash(Boundary::Append, 1);
}
#[test]
fn crash_after_stream_barriers() {
    crash(Boundary::Streams, 1);
}
#[test]
fn crash_after_pending_fsync() {
    crash(Boundary::Pending, 1);
}
#[test]
fn lost_publication_reply_is_idempotent_after_restore() {
    crash(Boundary::Directory, 2);
}

#[test]
fn cancellation_after_rename_or_directory_barrier_requires_restore() {
    for boundary in [Boundary::Rename, Boundary::Directory] {
        let s = Scratch::new();
        let cancel = AtomicBool::new(false);
        let ctx = context(&cancel);
        let mut r = baseline(&s, &ctx);
        let old = r.checkpoint().unwrap().clone();
        r.cancel_at = Some(boundary);
        assert!(matches!(
            r.sync(&mut sources()[4], &mut fresh, &ctx),
            Err(Error::UncertainPublication)
        ));
        assert!(r.poisoned());
        assert_eq!(r.checkpoint(), Some(&old));
        drop(r);
        cancel.store(false, Ordering::Release);
        let mut r = restore(&s, &ctx).unwrap();
        assert_eq!(r.checkpoint().unwrap().generation, 2);
        assert_eq!(r.sync(&mut sources()[4], &mut fresh, &ctx).unwrap().generation, 2);
    }
}

#[test]
fn checkpoint_scan_cancellation_stops_before_source_access_or_tail_repair() {
    for boundary in [Boundary::CheckpointRead, Boundary::CheckpointHash] {
        let s = Scratch::new();
        let cancel = AtomicBool::new(false);
        let ctx = context(&cancel);
        let mut r = baseline(&s, &ctx);
        let old = r.checkpoint().unwrap().clone();
        r.cancel_at = Some(boundary);
        let mut source = sources()[4].clone();
        assert!(matches!(r.sync(&mut source, &mut fresh, &ctx), Err(Error::Cancelled)));
        assert_eq!((source.heads, source.pages), (0, 0));
        assert!(r.poisoned());
        assert_eq!(r.checkpoint(), Some(&old));
        drop(r);
        cancel.store(false, Ordering::Release);
        let r = restore(&s, &ctx).unwrap();
        assert_eq!(r.checkpoint(), Some(&old));
    }
}
#[test]
fn crash_after_rename_uses_verified_survivor() {
    crash(Boundary::Rename, 2);
    // Simulate the other admissible power-loss directory survivor: only N remains.
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut r = baseline(&s, &ctx);
    r.fail_at = Some(Boundary::Rename);
    assert!(r.sync(&mut sources()[4], &mut fresh, &ctx).is_err());
    drop(r);
    for e in fs::read_dir(s.path()).unwrap() {
        let e = e.unwrap();
        if e.file_name().to_str().unwrap().starts_with("checkpoint-00000000000000000002-") {
            fs::remove_file(e.path()).unwrap();
        }
    }
    let mut r = restore(&s, &ctx).unwrap();
    assert_eq!(r.checkpoint().unwrap().generation, 1);
    assert_eq!(r.sync(&mut sources()[4], &mut fresh, &ctx).unwrap().generation, 2);
}
#[test]
fn interrupted_restore_preserves_committed_prefix() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut r = baseline(&s, &ctx);
    r.fail_at = Some(Boundary::Streams);
    assert!(r.sync(&mut sources()[4], &mut fresh, &ctx).is_err());
    drop(r);
    let mut r = Replica::open(&s.path(), pins(&config()), &config(), Limits::default()).unwrap();
    r.fail_at = Some(Boundary::TruncateInputs);
    assert!(matches!(r.recover(&mut fresh, &ctx), Err(Error::Durability { .. })));
    drop(r);
    let r = restore(&s, &ctx).unwrap();
    assert_eq!(r.checkpoint().unwrap().generation, 1);
    assert_eq!(fs::read(s.path().join(INPUTS)).unwrap(), sources()[1].inputs);
    assert_eq!(fs::read(s.path().join(EVENTS)).unwrap(), sources()[1].events);
}
#[test]
fn committed_corruption_is_unchanged() {
    for which in [INPUTS, EVENTS, "checkpoint"] {
        let s = Scratch::new();
        let cancel = AtomicBool::new(false);
        let ctx = context(&cancel);
        let r = baseline(&s, &ctx);
        drop(r);
        let path = if which == "checkpoint" {
            fs::read_dir(s.path())
                .unwrap()
                .map(Result::unwrap)
                .find(|e| e.file_name().to_str().unwrap().starts_with("checkpoint-"))
                .unwrap()
                .path()
        } else {
            s.path().join(which)
        };
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] = b'!';
        fs::write(&path, &bytes).unwrap();
        OpenOptions::new()
            .append(true)
            .open(s.path().join(EVENTS))
            .unwrap()
            .write_all(b"unpublished-tail")
            .unwrap();
        let corrupt = fs::read(&path).unwrap();
        let before = fs::read(s.path().join(EVENTS)).unwrap();
        assert!(restore(&s, &ctx).is_err());
        assert_eq!(fs::read(&path).unwrap(), corrupt);
        assert_eq!(fs::read(s.path().join(EVENTS)).unwrap(), before);
    }
}
#[test]
fn malformed_names_unknown_entries_and_chain_gaps_are_not_repaired() {
    for bad in ["checkpoint-bad.json", "unknown"] {
        let s = Scratch::new();
        let cancel = AtomicBool::new(false);
        let ctx = context(&cancel);
        let r = baseline(&s, &ctx);
        drop(r);
        let path = s.path().join(bad);
        fs::write(&path, b"secret").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(restore(&s, &ctx).is_err());
        assert_eq!(fs::read(path).unwrap(), b"secret");
    }
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut r = baseline(&s, &ctx);
    r.sync(&mut sources()[2], &mut fresh, &ctx).unwrap();
    drop(r);
    for e in fs::read_dir(s.path()).unwrap().map(Result::unwrap) {
        if e.file_name().to_str().unwrap().starts_with("checkpoint-00000000000000000001-") {
            fs::remove_file(e.path()).unwrap();
        }
    }
    assert!(restore(&s, &ctx).is_err());
}
#[test]
fn source_loss_and_cancellation_poison_without_claiming_success() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut r = baseline(&s, &ctx);
    let mut source = sources()[2].clone();
    source.lose = true;
    assert!(matches!(r.sync(&mut source, &mut fresh, &ctx), Err(Error::Source)));
    drop(r);
    let mut r = restore(&s, &ctx).unwrap();
    cancel.store(true, Ordering::Release);
    assert!(matches!(r.sync(&mut sources()[2], &mut fresh, &ctx), Err(Error::Cancelled)));
    assert!(r.poisoned());
    drop(r);
    cancel.store(false, Ordering::Release);
    assert_eq!(restore(&s, &ctx).unwrap().checkpoint().unwrap().generation, 1);
}
#[test]
fn foreign_pins_record_format_bad_pages_and_projection_refuse() {
    for mutation in 0..8 {
        let s = Scratch::new();
        let cancel = AtomicBool::new(false);
        let ctx = context(&cancel);
        let mut r = create(&s);
        let mut source = sources()[2].clone();
        match mutation {
            0 => source.frozen.head.source_id = digest(b"other"),
            1 => source.frozen.head.spec_sha256 = digest(b"other"),
            2 => source.frozen.head.config_sha256 = digest(b"other"),
            3 => source.frozen.head.world_sha256 = digest(b"other"),
            4 => source.frozen.head.record_format.version = 2,
            5 => source.bad_page = true,
            6 => {
                source.frozen.materialized.now += 1;
                source.frozen.head.materialized_sha256 =
                    digest(&canonical_bytes(&source.frozen.materialized).unwrap());
            }
            _ => source.frozen.head.events.sha256 = digest(b"wrong"),
        }
        assert!(r.sync(&mut source, &mut fresh, &ctx).is_err(), "mutation {mutation}");
        assert!(r.checkpoint().is_none());
    }
}
#[test]
fn unpublished_tail_is_not_fetched_and_small_pages_are_bounded() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut source = sources()[4].clone();
    source.inputs.extend(b"PRIVATE UNPUBLISHED TAIL");
    source.events.extend(b"PRIVATE UNPUBLISHED TAIL");
    let limits = Limits { page_bytes: 512, ..Limits::default() };
    let mut r = Replica::create(&s.path(), pins(&config()), &config(), limits).unwrap();
    r.sync(&mut source, &mut fresh, &ctx).unwrap();
    assert!(source.pages > 2);
    assert_eq!(fs::read(s.path().join(INPUTS)).unwrap(), sources()[4].inputs);
}
#[test]
fn exclusive_owner_modes_links_and_retained_directory() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut r = baseline(&s, &ctx);
    assert!(matches!(restore(&s, &ctx), Err(Error::Storage)));
    let moved = s.0.join("moved");
    fs::rename(s.path(), &moved).unwrap();
    fs::create_dir(s.path()).unwrap();
    r.sync(&mut sources()[4], &mut fresh, &ctx).unwrap();
    assert_eq!(fs::read(moved.join(INPUTS)).unwrap(), sources()[4].inputs);
    assert_eq!(fs::read_dir(s.path()).unwrap().count(), 0);
    drop(r);
    for kind in 0..4 {
        let s = Scratch::new();
        let r = baseline(&s, &ctx);
        drop(r);
        let p = s.path().join(INPUTS);
        match kind {
            0 => fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap(),
            1 => fs::hard_link(&p, s.0.join("alias")).unwrap(),
            2 => {
                fs::rename(&p, s.0.join("target")).unwrap();
                symlink(s.0.join("target"), &p).unwrap();
            }
            _ => fs::set_permissions(s.path(), fs::Permissions::from_mode(0o750)).unwrap(),
        }
        assert!(matches!(restore(&s, &ctx), Err(Error::Storage)));
    }
}
#[test]
fn generation_zero_recovers_partial_unpublished_frames() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let r = create(&s);
    drop(r);
    fs::write(s.path().join(INPUTS), b"{\"torn\":").unwrap();
    let r = restore(&s, &ctx).unwrap();
    assert!(r.checkpoint().is_none());
    assert!(fs::read(s.path().join(INPUTS)).unwrap().is_empty());
}
#[test]
fn deadline_and_lowered_disk_budget_refuse() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = Context { deadline: Instant::now(), cancelled: &cancel };
    let mut r = create(&s);
    assert!(matches!(r.sync(&mut sources()[1], &mut fresh, &ctx), Err(Error::Deadline)));
    let s = Scratch::new();
    let ctx = context(&cancel);
    let mut r = Replica::create(
        &s.path(),
        pins(&config()),
        &config(),
        Limits { disk_bytes: 1024, ..Limits::default() },
    )
    .unwrap();
    assert!(matches!(r.sync(&mut sources()[4], &mut fresh, &ctx), Err(Error::Bounds)));
}

#[test]
fn source_advancement_during_fetch_does_not_replace_the_frozen_head() {
    struct Advancing {
        old: Source,
        new: Source,
        advanced: bool,
        heads: usize,
    }
    impl CommittedSource for Advancing {
        fn head(&mut self, _: &Context<'_>) -> Result<FrozenHead, Error> {
            self.heads += 1;
            Ok(if self.advanced { self.new.frozen.clone() } else { self.old.frozen.clone() })
        }
        fn page(&mut self, r: &PageRequest, c: &Context<'_>) -> Result<Page, Error> {
            self.advanced = true;
            if r.head_sha256 == self.old.frozen.head.sha256()? {
                self.old.page(r, c)
            } else {
                self.new.page(r, c)
            }
        }
    }
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut source = Advancing {
        old: sources()[2].clone(),
        new: sources()[4].clone(),
        advanced: false,
        heads: 0,
    };
    let mut r = create(&s);
    let first = r.sync(&mut source, &mut fresh, &ctx).unwrap();
    assert_eq!(first.head, source.old.frozen.head);
    assert_eq!(source.heads, 1);
    let next = r.sync(&mut source, &mut fresh, &ctx).unwrap();
    assert_eq!(next.head, source.new.frozen.head);
    assert_eq!(source.heads, 2);
}

#[test]
fn cancellation_during_paging_preserves_committed_prefix_until_restore() {
    struct Cancelling(Source);
    impl CommittedSource for Cancelling {
        fn head(&mut self, c: &Context<'_>) -> Result<FrozenHead, Error> {
            self.0.head(c)
        }
        fn page(&mut self, r: &PageRequest, c: &Context<'_>) -> Result<Page, Error> {
            let p = self.0.page(r, c)?;
            if self.0.pages == 2 {
                c.cancelled.store(true, Ordering::Release);
            }
            Ok(p)
        }
    }
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let mut r = baseline(&s, &ctx);
    let old = r.checkpoint().unwrap().clone();
    let mut source = Cancelling(sources()[4].clone());
    assert!(matches!(r.sync(&mut source, &mut fresh, &ctx), Err(Error::Cancelled)));
    assert!(r.poisoned());
    assert_eq!(r.checkpoint(), Some(&old));
    drop(r);
    cancel.store(false, Ordering::Release);
    let r = restore(&s, &ctx).unwrap();
    assert_eq!(r.checkpoint(), Some(&old));
    assert_eq!(fs::read(s.path().join(INPUTS)).unwrap(), sources()[1].inputs);
}

#[test]
fn unlogged_close_before_open_is_not_invented_by_recovery() {
    let s = Scratch::new();
    let cancel = AtomicBool::new(false);
    let ctx = context(&cancel);
    let rec = Recorder::new();
    let mut engine = Engine::new(
        &serde_json::from_slice(&config()).unwrap(),
        Box::new(EchoWorld::new()),
        rec.sinks(),
    )
    .unwrap();
    engine.close(0, "preflight failed");
    let mut source = snapshot(&mut engine, &rec, 0, &pins(&config()));
    assert!(source.inputs.is_empty());
    let mut r = create(&s);
    assert!(matches!(r.sync(&mut source, &mut fresh, &ctx), Err(Error::Replay)));
}

#[test]
fn strict_frozen_head_decode_and_debug_redact_private_final() {
    let source = sources()[4].clone();
    let raw = canonical_bytes(&source.frozen).unwrap();
    assert_eq!(
        FrozenHead::from_bytes(&raw, &pins(&config()), Limits::default()).unwrap(),
        source.frozen
    );
    let mut value: Value = serde_json::from_slice(&raw).unwrap();
    value["argv"] = json!(["secret"]);
    assert!(matches!(
        FrozenHead::from_bytes(
            &canonical_bytes(&value).unwrap(),
            &pins(&config()),
            Limits::default()
        ),
        Err(Error::Format)
    ));
    let mut projection = source.frozen.materialized;
    projection.final_document = Some(json!({"private":"NEVER-PRINT"}));
    assert!(!format!("{projection:?}").contains("NEVER-PRINT"));
}
