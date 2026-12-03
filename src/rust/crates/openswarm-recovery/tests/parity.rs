//! Portable contract evidence: trusted SDK programs, never a native isolation claim.
//! Every market input cut is replayed with a fresh World. Closed projections cover all 14 worlds.
use std::{
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use openswarm_engine::{Engine, Recorder, State, World};
use openswarm_proto::Input;
use openswarm_record::format::RecordFormat;
use openswarm_recovery::{
    canonical_bytes, digest, verify_prefix, Context, Error, Extent, FrozenHead, Head, Limits, Pins,
    Projection,
};
use openswarm_world_transport::{ProgramOptions, ProgramWorld};
use serde_json::Value;

const FIXTURES: &[(&str, &str)] = &[
    ("lab-market-8", "market"),
    ("lab-sites-12", "sites"),
    ("lab-jobs-12", "jobs"),
    ("lab-recall-12", "recall"),
    ("lab-echo-12", "lab-echo"),
    ("lab-blackout-12", "blackout"),
    ("lab-relay-12", "relay"),
    ("lab-assembly-12", "assembly"),
    ("lab-dispatch-12", "dispatch"),
    ("lab-escrow-12", "escrow"),
    ("lab-audit-12", "audit"),
    ("lab-quorum-12", "quorum"),
    ("lab-wildfire-12", "wildfire"),
    ("lab-dossier-12", "dossier"),
];
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}
fn world(name: &str) -> Result<Box<dyn World>, Error> {
    let py = std::env::var("OPENSWARM_PYTHON")
        .expect("set OPENSWARM_PYTHON to the isolated SDK Python; this prerequisite never skips");
    let src = root().join("py/openswarm/src").display().to_string();
    let code=format!("import sys; sys.path.insert(0,{src:?}); from openswarm.host import main; sys.exit(main([{name:?}]))");
    ProgramWorld::spawn(
        &[py, "-IB".into(), "-c".into(), code],
        ProgramOptions { call_ms: 5_000, init_ms: 30_000, stderr: None },
    )
    .map(|w| Box::new(w) as Box<dyn World>)
    .map_err(|_| Error::World)
}
struct Fixture {
    config: Value,
    inputs: Vec<Input>,
    input_raw: Vec<u8>,
    event_raw: Vec<u8>,
    final_document: Value,
    pins: Pins,
}
fn fixture(name: &str) -> Fixture {
    let p = root().join("tests/fixtures").join(name);
    let config: Value =
        serde_json::from_slice(&std::fs::read(p.join("config.json")).unwrap()).unwrap();
    let input_raw = std::fs::read(p.join("inputs.jsonl")).unwrap();
    let event_raw = std::fs::read(p.join("events.jsonl")).unwrap();
    let inputs = openswarm_record::strict::inputs(&input_raw).unwrap();
    let final_document =
        serde_json::from_slice(&std::fs::read(p.join("final.json")).unwrap()).unwrap();
    let pins = Pins {
        source_id: digest(name.as_bytes()),
        spec_sha256: digest(b"portable-test-spec"),
        config_sha256: digest(&canonical_bytes(&config).unwrap()),
        world_sha256: digest(b"caller-trusted-sdk"),
    };
    Fixture { config, inputs, input_raw, event_raw, final_document, pins }
}
fn apply(engine: &mut Engine, i: &Input) {
    match i.k.as_str() {
        "open" => {
            engine.open(i.t);
        }
        "act" => {
            engine.act(i.t, i.agent.as_deref().unwrap(), i.body.as_ref().unwrap());
        }
        "close" => {
            engine.close(i.t, i.why.as_deref().unwrap_or("closed"));
        }
        _ => panic!("validated input kind"),
    }
}
fn freeze(
    engine: &mut Engine,
    rec: &Recorder,
    t: i64,
    pins: &Pins,
) -> (FrozenHead, Vec<u8>, Vec<u8>) {
    let input_raw: Vec<u8> =
        rec.inputs().iter().flat_map(|i| canonical_bytes(i).unwrap()).collect();
    let event_raw: Vec<u8> =
        rec.events().iter().flat_map(|e| canonical_bytes(e).unwrap()).collect();
    let final_document = (engine.state() == State::Closed).then(|| engine.final_state());
    let materialized = Projection {
        state: engine.state().as_str().into(),
        seq: engine.seq(),
        cursor: engine.cursor(),
        now: engine.now(),
        opened: engine.opened(),
        next_timer: engine.next_timer(),
        final_document,
    };
    let head = Head {
        schema: "openswarm.replica-head.v1".into(),
        record_format: RecordFormat::current(),
        source_id: pins.source_id.clone(),
        spec_sha256: pins.spec_sha256.clone(),
        config_sha256: pins.config_sha256.clone(),
        world_sha256: pins.world_sha256.clone(),
        through_t: t,
        inputs: Extent::from_bytes(&input_raw),
        events: Extent::from_bytes(&event_raw),
        materialized_sha256: digest(&canonical_bytes(&materialized).unwrap()),
    };
    (FrozenHead { head, materialized }, input_raw, event_raw)
}
#[test]
fn market_every_input_cut_matches_full_replay_prefix_and_closed_final() {
    let f = fixture("lab-market-8");
    let cancel = AtomicBool::new(false);
    let ctx = Context { deadline: Instant::now() + Duration::from_secs(180), cancelled: &cancel };
    let rec = Recorder::new();
    let mut engine = Engine::new(&f.config, world("market").unwrap(), rec.sinks()).unwrap();
    let mut cuts = vec![freeze(&mut engine, &rec, 0, &f.pins)];
    for i in &f.inputs {
        apply(&mut engine, i);
        cuts.push(freeze(&mut engine, &rec, i.t, &f.pins));
    }
    // This fixture's remaining close/standings timers occur after the last input. Capturing
    // explicit timer transitions here keeps event sequence attribution identical to the full
    // fixture replay.
    let deadline = engine.opened().unwrap() + engine.duration_ms();
    engine.advance(deadline);
    cuts.push(freeze(&mut engine, &rec, deadline, &f.pins));
    assert_eq!(cuts.last().unwrap().2, f.event_raw);
    assert_eq!(
        cuts.last().unwrap().0.materialized.final_document.as_ref(),
        Some(&f.final_document)
    );
    for (cut, (frozen, inputs, events)) in cuts.iter().enumerate() {
        assert_eq!(
            events.as_slice(),
            &f.event_raw[..events.len()],
            "full replay prefix at cut {cut}"
        );
        let mut fresh = |_: &Context<'_>| world("market");
        let got =
            verify_prefix(&f.config, frozen, inputs, events, &mut fresh, &ctx, Limits::default())
                .unwrap_or_else(|e| panic!("cut {cut}: {e}"));
        assert_eq!(&got, &frozen.materialized);
    }
}
#[test]
fn all_fourteen_closed_prefix_projections_match_final_json() {
    let cancel = AtomicBool::new(false);
    let ctx = Context { deadline: Instant::now() + Duration::from_secs(180), cancelled: &cancel };
    for &(fixture_name, name) in FIXTURES {
        let f = fixture(fixture_name);
        let rec = Recorder::new();
        let mut engine = Engine::new(&f.config, world(name).unwrap(), rec.sinks()).unwrap();
        for i in &f.inputs {
            apply(&mut engine, i);
        }
        let deadline = engine.opened().unwrap() + engine.duration_ms();
        let through_t = if engine.state() == State::Open {
            engine.advance(deadline);
            deadline
        } else {
            f.inputs.last().unwrap().t
        };
        let (frozen, inputs, events) = freeze(&mut engine, &rec, through_t, &f.pins);
        assert_eq!(inputs, f.input_raw, "{fixture_name} input parity");
        assert_eq!(events, f.event_raw, "{fixture_name} event parity");
        assert_eq!(
            frozen.materialized.final_document.as_ref(),
            Some(&f.final_document),
            "{fixture_name} final parity"
        );
        let mut fresh = |_: &Context<'_>| world(name);
        let got = verify_prefix(
            &f.config,
            &frozen,
            &f.input_raw,
            &f.event_raw,
            &mut fresh,
            &ctx,
            Limits::default(),
        )
        .unwrap_or_else(|e| panic!("{fixture_name}: {e}"));
        assert_eq!(got.final_document.as_ref(), Some(&f.final_document));
    }
}
