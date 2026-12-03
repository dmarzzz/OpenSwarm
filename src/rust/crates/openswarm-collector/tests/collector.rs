//! The collector against a real recorded run: golden kind counts, snapshot equivalence, restarts,
//! live-off and redaction (SPEC §9 tests 1, 2, 4, 6, 8, 9).
//!
//! **The fixture** `tests/fixtures/nanocodex-5-60s` is the first 60 s of every JSONL record of
//! `nanocodex-5-20261014t033949z` (5 nanocodex agents in commons, 300 s, recorded 2026-10-14 before
//! P1, P2 and P5: no `plan.json`, no `atMs` on timings, no `calls.jsonl`, no `up`/`guestT` on
//! facts), plus its small JSON documents whole; `tests/fixtures/trim.py` made it. **The golden
//! counts** in `tests/fixtures/nanocodex-5-60s.counts.json` are what this implementation builds
//! from it. Regenerate both when P1, P2 or P5 land (a run recorded with them gains `plan.json`,
//! stamped timings and `dispatched` calls): record a run, run `trim.py` on it, then run these tests
//! with `OSW_BLESS=1` to rewrite the counts, and review the diff.

use std::{
    collections::BTreeMap,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use openswarm_collector::{
    bundle,
    collector::{CURSOR, LIVE_DIR, METRICS, ROW, SNAPSHOT, STREAM},
    event::Event,
    merge::HOLD_MS,
    pipeline,
    reduce::reduce,
    tar, Archive, Collector,
};
use serde_json::{json, Value};

mod common;

const FIXTURE: &str = "nanocodex-5-60s";
const DOCS_AT_START: [&str; 4] = ["config.json", "gateway.json", "world.json", "spec.toml"];
const JSONL: [&str; 10] = [
    "services.jsonl",
    "facts.jsonl",
    "timings.jsonl",
    "probes.jsonl",
    "inputs.jsonl",
    "events.jsonl",
    "calls.jsonl",
    "spend.jsonl",
    "access.jsonl",
    "stats.jsonl",
];

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// A fresh, owned run directory named like the fixture (the rid is the directory's name).
fn scratch(test: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("osw-collector-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let run = root.join(FIXTURE);
    fs::create_dir_all(&run).unwrap();
    (root, run)
}

fn copy_all(run: &Path) {
    for e in fs::read_dir(fixtures().join(FIXTURE)).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), run.join(e.file_name())).unwrap();
    }
}

fn kinds(events: &[Event]) -> BTreeMap<String, u64> {
    let mut c = BTreeMap::new();
    for e in events {
        *c.entry(e.kind.clone()).or_default() += 1;
    }
    c
}

fn read_stream(run: &Path) -> Vec<Event> {
    fs::read_to_string(run.join(LIVE_DIR).join(STREAM))
        .unwrap()
        .lines()
        .map(|l| Event::from_json(&serde_json::from_str(l).unwrap()).unwrap())
        .collect()
}

fn read_json(p: &Path) -> Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}

/// The raw `input_tokens` and `output_tokens` summed over every line of a gateway record.
fn token_sums(record: &Path) -> (i64, i64) {
    fs::read_to_string(record).unwrap().lines().fold((0, 0), |(i, o), l| {
        let v: Value = serde_json::from_str(l).unwrap();
        (i + v["input_tokens"].as_i64().unwrap_or(0), o + v["output_tokens"].as_i64().unwrap_or(0))
    })
}

/// A file's lines with the time each was written.
type Timed = Vec<(i64, Vec<u8>)>;

/// When a producer wrote a fixture line (unix ms): its arrival stamp for facts, probes and
/// services; the matching guest fact's for a timings line; the sequencer's `t` for inputs, stats
/// and calls; the world's open plus game time for events; the finish (`at_ms + ms`) for spend and
/// access lines, which are written when their request ends.
fn write_times(src: &Path) -> Vec<(&'static str, Timed)> {
    let lines = |f: &str| -> Vec<(Value, Vec<u8>)> {
        fs::read(src.join(f))
            .map(|b| {
                b.split_inclusive(|&c| c == b'\n')
                    .map(|l| (serde_json::from_slice(l).unwrap(), l.to_vec()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let facts = lines("facts.jsonl");
    let fact_at = |agent: &str, phase: &str, ms: Option<i64>| {
        facts
            .iter()
            .map(|f| &f.0)
            .find(|f| {
                f["k"] == "timing" &&
                    f["agent"] == agent &&
                    f["phase"] == phase &&
                    (ms.is_none() || f["ms"].as_i64() == ms)
            })
            .and_then(|f| f["atMs"].as_i64())
    };
    let open_t = lines("inputs.jsonl")
        .iter()
        .find(|l| l.0["k"] == "open")
        .and_then(|l| l.0["t"].as_i64())
        .unwrap();
    let mut out = Vec::new();
    for f in JSONL {
        let mut last = 0;
        let mut timed = Vec::new();
        for (v, bytes) in lines(f) {
            let n = |k: &str| v[k].as_i64();
            let t = match f {
                "facts.jsonl" | "probes.jsonl" | "services.jsonl" => n("atMs"),
                "timings.jsonl" => n("atMs").or_else(|| {
                    let agent = v["agent"].as_str().unwrap_or_default();
                    match (v["source"].as_str(), v["phase"].as_str().unwrap_or_default()) {
                        (Some("guest"), p) => fact_at(agent, p, n("ms")),
                        (_, "start") => fact_at(agent, "boot", None),
                        (_, p) => fact_at(agent, p, None),
                    }
                }),
                "inputs.jsonl" | "stats.jsonl" => n("t"),
                "calls.jsonl" => n("t").or(n("at_ms")),
                "events.jsonl" => n("t").map(|g| open_t + g),
                _ => n("at_ms").map(|a| a + n("ms").unwrap_or(0)),
            };
            // a file is written in order: a line is never written before the one above it
            last = t.unwrap_or(last).max(last);
            timed.push((last, bytes));
        }
        out.push((f, timed));
    }
    out
}

/// Grow a run directory toward the fixture the way its producers wrote it: the start documents
/// first, then every `step_ms` of host time each file's lines written by then, plus the first half
/// of its next line (a torn write); then `final.json`, `replay.json` and the manifest. Calls
/// `between(now)` after each growth with the host clock at that moment.
fn grow(run: &Path, step_ms: i64, between: impl FnMut(i64)) {
    grow_from(&fixtures().join(FIXTURE), run, step_ms, between);
}

/// [`grow`] from any source directory shaped like the fixture.
fn grow_from(src: &Path, run: &Path, step_ms: i64, mut between: impl FnMut(i64)) {
    let src = src.to_path_buf();
    for d in DOCS_AT_START {
        fs::copy(src.join(d), run.join(d)).unwrap();
    }
    let files = write_times(&src);
    let start = read_json(&src.join("config.json"))["clock"]["epochMs"].as_i64().unwrap();
    let end = files.iter().flat_map(|f| f.1.iter().map(|l| l.0)).max().unwrap();
    // bytes written per file
    let mut written: Vec<usize> = vec![0; files.len()];
    let whole: Vec<Vec<u8>> =
        files.iter().map(|f| f.1.iter().flat_map(|l| l.1.clone()).collect()).collect();
    let mut t = start;
    loop {
        let last = t > end;
        for (i, (name, lines)) in files.iter().enumerate() {
            let all = &whole[i];
            let mut upto = 0;
            let mut next_half = None;
            for (lt, bytes) in lines {
                if *lt <= t || last {
                    upto += bytes.len();
                } else {
                    next_half = Some(bytes.len() / 2);
                    break;
                }
            }
            let target = upto + next_half.unwrap_or(0);
            if target > written[i] {
                let mut f =
                    fs::OpenOptions::new().create(true).append(true).open(run.join(name)).unwrap();
                f.write_all(&all[written[i]..target]).unwrap();
                written[i] = target;
            }
        }
        if last {
            for d in ["final.json", "replay.json", "manifest.json"] {
                fs::copy(src.join(d), run.join(d)).unwrap();
            }
        }
        // the collector polls a little after the newest write, inside the hold, so lines are held
        between(t + HOLD_MS / 2);
        if last {
            return;
        }
        t += step_ms;
    }
}

#[test]
fn golden_kind_counts() {
    let events = pipeline::build(&fixtures().join(FIXTURE)).unwrap();
    let got = kinds(&events);
    let path = fixtures().join(format!("{FIXTURE}.counts.json"));
    if std::env::var_os("OSW_BLESS").is_some() {
        assert!(std::env::var_os("CI").is_none(), "OSW_BLESS is refused under CI");
        fs::write(&path, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
        panic!("blessed {}: review the diff, then rerun without OSW_BLESS", path.display());
    }
    let want: BTreeMap<String, u64> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(got, want);
    // seq from 1, gapless; the plan first and the seal last; time never goes backwards in a build
    assert!(events.iter().enumerate().all(|(i, e)| e.seq == i as u64 + 1));
    assert_eq!(events.first().map(|e| e.kind.as_str()), Some("run.plan"));
    assert_eq!(events.last().map(|e| e.kind.as_str()), Some("run.sealed"));
    // the run digest over the manifest's file table, as computed independently (Python hashlib)
    assert_eq!(
        events.last().unwrap().data["digest"],
        "sha256:846b543be0a9d12ccd158bf3eb426ec723d11a8767e0732b1003b867667331f4"
    );
    let before_seal = &events[..events.len() - 3];
    assert!(before_seal.windows(2).all(|w| w[0].t <= w[1].t), "a sealed build is in time order");
    // every agent event names agent-N with its slot
    for e in &events {
        if let Some(a) = &e.agent {
            let n: u64 = a.strip_prefix("agent-").and_then(|n| n.parse().ok()).expect(a);
            assert_eq!(e.slot, Some(n), "{a} in {}", e.kind);
        }
    }
    // the guests send no up/guestT yet: one clock probe per agent
    let clock = events.iter().filter(|e| e.kind == "probe" && e.data["name"] == "clock").count();
    assert_eq!(clock, 5);
}

#[test]
fn the_snapshot_is_the_reduction_of_the_stream_at_every_head() {
    let (root, run) = scratch("snapshot");
    let mut c = Collector::open(&run, None).unwrap();
    let mut checked = 0;
    grow(&run, 500, |now| {
        c.step(now).unwrap();
        let snap = run.join(LIVE_DIR).join(SNAPSHOT);
        if snap.exists() {
            let s = read_json(&snap);
            let head = s["head"].as_u64().unwrap() as usize;
            let stream = read_stream(&run);
            let r = reduce(c.rid(), "local", &stream[..head]);
            assert_eq!(r.to_json(), s, "at head {head}");
            checked += 1;
        }
    });
    assert!(c.done());
    let stream = read_stream(&run);
    let s = read_json(&run.join(LIVE_DIR).join(SNAPSHOT));
    assert_eq!(s["head"].as_u64(), Some(stream.len() as u64));
    assert_eq!(reduce(c.rid(), "local", &stream).to_json(), s);
    assert!(checked > 1, "snapshots were written along the way");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_live_build_has_the_sealed_builds_events() {
    let (root, run) = scratch("live");
    let mut c = Collector::open(&run, None).unwrap();
    grow(&run, 250, |now| {
        c.step(now).unwrap();
    });
    assert!(c.done());
    let live = read_stream(&run);
    let sealed = pipeline::build(&fixtures().join(FIXTURE)).unwrap();
    assert_eq!(kinds(&live), kinds(&sealed));
    assert!(live.iter().enumerate().all(|(i, e)| e.seq == i as u64 + 1));
    let row = read_json(&run.join(LIVE_DIR).join(ROW));
    assert_eq!(
        (row["state"].as_str(), row["ok"].as_bool(), row["agents"].as_u64()),
        (Some("sealed"), Some(true), Some(5))
    );
    assert!(row["rev"].as_u64().unwrap() > 1);
    // the reference conformance suite's bound: about 500, a digest and a long run name cost
    assert!(row.to_string().len() <= 576, "{row}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_restart_keeps_every_seq_and_continues_exactly() {
    // the same growth and clock, once straight through and once with the collector killed and
    // reopened at every step: the streams are byte-identical
    let (root_a, run_a) = scratch("straight");
    let mut c = Collector::open(&run_a, None).unwrap();
    grow(&run_a, 700, |now| {
        c.step(now).unwrap();
    });
    let (root_b, run_b) = scratch("restarted");
    grow(&run_b, 700, |now| {
        let mut c = Collector::open(&run_b, None).unwrap();
        c.step(now).unwrap();
    });
    let a = fs::read(run_a.join(LIVE_DIR).join(STREAM)).unwrap();
    let b = fs::read(run_b.join(LIVE_DIR).join(STREAM)).unwrap();
    assert_eq!(String::from_utf8(a).unwrap(), String::from_utf8(b).unwrap());
    // the rows match but for rev, which counts writes
    let mut ra = read_json(&run_a.join(LIVE_DIR).join(ROW));
    let mut rb = read_json(&run_b.join(LIVE_DIR).join(ROW));
    assert!(rb["rev"].as_u64() >= ra["rev"].as_u64());
    ra["rev"] = Value::Null;
    rb["rev"] = Value::Null;
    assert_eq!(ra, rb);
    fs::remove_dir_all(&root_a).unwrap();
    fs::remove_dir_all(&root_b).unwrap();
}

#[test]
fn an_uncommitted_tail_is_truncated_and_a_stream_without_its_cursor_is_refused() {
    let (root, run) = scratch("tail");
    copy_all(&run);
    let mut c = Collector::open(&run, None).unwrap();
    c.step(0).unwrap();
    drop(c);
    let stream = run.join(LIVE_DIR).join(STREAM);
    let good = fs::read(&stream).unwrap();
    // a crash after an append, before its cursor
    let mut f = fs::OpenOptions::new().append(true).open(&stream).unwrap();
    f.write_all(b"{\"seq\":99999,\"kind\":\"probe\",\"t\":0}\n{\"seq\":").unwrap();
    drop(f);
    let c = Collector::open(&run, None).unwrap();
    assert_eq!(fs::read(&stream).unwrap(), good);
    assert_eq!(c.seq() as usize, good.iter().filter(|&&b| b == b'\n').count());
    drop(c);
    fs::remove_file(run.join(LIVE_DIR).join(CURSOR)).unwrap();
    let e = Collector::open(&run, None).unwrap_err();
    assert!(matches!(e, openswarm_collector::Error::Corrupt(_)), "{e}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_live_off_run_is_not_read_until_its_manifest_then_built_in_one_pass() {
    let (root, run) = scratch("liveoff");
    let plan = serde_json::json!({
        "schema": "openswarm.plan/1", "live": false, "spec": "nanocodex-5",
        "world": {"name": "commons", "seed": 3, "durationS": 300.0},
        "agents": (1..=5).map(|i| serde_json::json!({"agent": format!("agent-{i}"), "slot": i,
            "client": "nanocodex", "model": "gpt-6-luna", "policy": "greedy"})).collect::<Vec<_>>(),
        "services": ["gateway", "world", "edge"], "host": {"name": "bench-1", "os": "macos"},
        "atMs": 1_791_949_189_789_i64,
    });
    fs::write(run.join("plan.json"), plan.to_string()).unwrap();
    let mut c = Collector::open(&run, None).unwrap();
    let mut dark_states: Vec<String> = Vec::new();
    grow(&run, 5_000, |now| {
        let sealed = run.join("manifest.json").exists();
        c.step(now).unwrap();
        if !sealed {
            for f in [STREAM, CURSOR, SNAPSHOT] {
                assert!(!run.join(LIVE_DIR).join(f).exists(), "no {f} while live is off");
            }
            let row = read_json(&run.join(LIVE_DIR).join(ROW));
            assert_eq!(
                (row["live"].as_bool(), row["name"].as_str()),
                (Some(false), Some("nanocodex-5-60s"))
            );
            assert!(row.get("acts").is_none() && row.get("phase").is_none(), "{row}");
            dark_states.push(row["state"].as_str().unwrap().to_string());
        }
    });
    assert!(c.done());
    // coarse states from which records exist, never going back (the growth here starts torn
    // lines in every file at once, so it may go straight to live)
    let rank = |s: &str| ["planned", "booting", "live"].iter().position(|x| *x == s).unwrap();
    assert!(dark_states.windows(2).all(|w| rank(&w[0]) <= rank(&w[1])), "{dark_states:?}");
    assert_eq!(dark_states.last().map(String::as_str), Some("live"));
    let row = read_json(&run.join(LIVE_DIR).join(ROW));
    assert_eq!((row["state"].as_str(), row["live"].as_bool()), (Some("sealed"), Some(false)));
    assert!(row["digest"].as_str().is_some_and(|d| d.starts_with("sha256:")), "{row}");
    let events = read_stream(&run);
    let first = &events[0];
    assert_eq!((first.kind.as_str(), first.data["live"].as_bool()), ("run.plan", Some(false)));
    let line: Value = serde_json::from_str(
        fs::read_to_string(run.join(LIVE_DIR).join(STREAM)).unwrap().lines().next().unwrap(),
    )
    .unwrap();
    assert_eq!(line["host"], "bench-1", "the plan names the host");
    // the event flattens the plan into the envelope, prefixing only what collides
    assert_eq!(
        (line["schema"].as_str(), &line["x_host"]["name"]),
        (Some("openswarm.plan/1"), &json!("bench-1"))
    );
    // the snapshot's plan is plan.json as written (as parsed)
    let snap = read_json(&run.join(LIVE_DIR).join(SNAPSHOT));
    assert_eq!(snap["plan"], read_json(&run.join("plan.json")));
    // the same events as a live build, apart from the plan
    let mut sealed = kinds(&pipeline::build(&fixtures().join(FIXTURE)).unwrap());
    let mut got = kinds(&events);
    sealed.remove("run.plan");
    assert_eq!(got.remove("run.plan"), Some(1));
    assert_eq!(got, sealed);
    fs::remove_dir_all(&root).unwrap();
}

/// Secrets, paths and addresses planted in every field the collector copies: world open's task,
/// params, budget, channels and agents; final's unit, scores and ranks; every plan string; a failed
/// probe's detail; a log line; an action's verb and text; and a held line.
const PLANTED: [&str; 10] = [
    "/Users/",
    "/etc/",
    "x.sock",
    "secret.key",
    "sk-abcdefghij",
    "h.example",
    "local/",
    "/x:/y",
    "path=/",
    "lab-keys",
];

fn plant(dir: &Path) {
    let edit = |name: &str, f: &dyn Fn(usize, &mut Value)| {
        let text = fs::read_to_string(dir.join(name)).unwrap();
        let out: String = text
            .lines()
            .enumerate()
            .map(|(i, l)| {
                let mut v: Value = serde_json::from_str(l).unwrap();
                f(i, &mut v);
                v.to_string() + "\n"
            })
            .collect();
        fs::write(dir.join(name), out).unwrap();
    };
    edit("events.jsonl", &|i, v| {
        if i == 0 {
            let d = &mut v["data"];
            d["task"] = "key_file=/Users/x/secret.key".into();
            d["params"] =
                serde_json::json!({"note": "path=/x:/y", "url": "https://h.example:443/v1"});
            d["budget"] = serde_json::json!({"/etc/shadow": "x.sock", "keyFile": "/k"});
            d["channels"] = serde_json::json!({"topology": "token sk-abcdefghijklmnopqrstuvwx"});
            d["agents"] = serde_json::json!(["local/agent-9", "/Users/a"]);
        }
    });
    edit("facts.jsonl", &|i, v| match i {
        2 => {
            v["ok"] = false.into();
            v["detail"] = "key_file=/Users/x/.config/lab-keys/openai.key path=/x:/y".into();
        }
        3 => {
            *v = serde_json::json!({"k": "log", "line": "open x.sock and h.example:8080 /etc/passwd",
            "agent": "local/agent-3", "atMs": v["atMs"]})
        }
        _ => {}
    });
    edit("inputs.jsonl", &|i, v| {
        if i == 1 {
            v["body"] = serde_json::json!({"a": "key_file=/Users/verb", "text": "cat /Users/act/secret.key"});
        }
    });
    let mut fin = read_json(&dir.join("final.json"));
    fin["unit"] = "/Users/unit".into();
    fin["scores"]["local/agent-1"] = 1.into();
    fin["scores"]["/Users/k"] = 2.into();
    fin["ranks"]["x.sock"] = 3.into();
    fs::write(dir.join("final.json"), fin.to_string()).unwrap();
    let plan = serde_json::json!({
        "schema": "openswarm.plan/1", "live": true, "spec": "/Users/plan/spec.toml",
        "world": {"name": "commons", "seed": 3, "durationS": 300.0, "channels": {"x": "path=/x:/y"}},
        "agents": (1..=5).map(|i| serde_json::json!({"agent": format!("local/agent-{i}"), "slot": i,
            "client": "nanocodex", "model": "gpt-6-luna", "policy": "greedy"})).collect::<Vec<_>>(),
        "services": ["gateway", "world", "edge"], "sandbox": {"kind": "apple", "runtime": "x.sock"},
        "image": {"reference": "https://h.example:443/img", "digest": null},
        "gateway": {"mode": "openai", "key_file": "/Users/x/lab-keys/k"},
        "host": {"name": "bench-1", "os": "macos"},
    });
    fs::write(dir.join("plan.json"), plan.to_string()).unwrap();
}

fn assert_clean(what: &str, text: &str) {
    for bad in PLANTED {
        assert!(!text.contains(bad), "{what} contains {bad}");
    }
}

#[test]
fn nothing_secret_or_local_reaches_any_output() {
    let (root, run) = scratch("redaction");
    let src = root.join("planted");
    fs::create_dir_all(&src).unwrap();
    for e in fs::read_dir(fixtures().join(FIXTURE)).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), src.join(e.file_name())).unwrap();
    }
    plant(&src);
    fs::copy(src.join("plan.json"), run.join("plan.json")).unwrap();
    let mut c = Collector::open(&run, None).unwrap();
    let mut held = 0;
    grow_from(&src, &run, 700, |now| {
        c.step(now).unwrap();
        // the cursor mid-run: lines held for ordering are offsets, never their text
        if let Ok(text) = fs::read_to_string(run.join(LIVE_DIR).join(CURSOR)) {
            assert_clean("cursor.json", &text);
            let v: Value = serde_json::from_str(&text).unwrap();
            held += v["pipeline"]["merge"]["ready"].as_array().map_or(0, Vec::len);
            held += v["pipeline"]["merge"]["waiting"].as_array().map_or(0, Vec::len);
        }
    });
    assert!(c.done());
    assert!(held > 0, "some cursor held lines");
    for f in [STREAM, CURSOR, ROW, SNAPSHOT] {
        let p = run.join(LIVE_DIR).join(f);
        assert_clean(f, &fs::read_to_string(&p).unwrap());
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600, "{f}");
    }
    use std::os::unix::fs::PermissionsExt as _;
    let mode = fs::metadata(run.join(LIVE_DIR)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    // what was planted is still there in some form, scrubbed
    let stream = read_stream(&run);
    let open = stream.iter().find(|e| e.kind == "world.open").unwrap();
    assert_eq!(open.data["task"], "key_file=<path>");
    let closed = stream.iter().find(|e| e.kind == "world.closed").unwrap();
    assert_eq!(closed.data["scores"]["agent-1"], 1);
    // the producers' files are untouched
    for e in fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        assert_eq!(fs::read(e.path()).unwrap(), fs::read(run.join(e.file_name())).unwrap());
    }
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_restart_rereads_held_lines_from_their_files() {
    // reopen at every step: held lines come back from their offsets, the stream is the same
    let (root_a, run_a) = scratch("held-a");
    let mut c = Collector::open(&run_a, None).unwrap();
    grow(&run_a, 300, |now| {
        c.step(now).unwrap();
    });
    drop(c);
    let (root_b, run_b) = scratch("held-b");
    grow(&run_b, 300, |now| {
        Collector::open(&run_b, None).unwrap().step(now).unwrap();
    });
    assert_eq!(
        fs::read_to_string(run_a.join(LIVE_DIR).join(STREAM)).unwrap(),
        fs::read_to_string(run_b.join(LIVE_DIR).join(STREAM)).unwrap()
    );
    fs::remove_dir_all(&root_a).unwrap();
    fs::remove_dir_all(&root_b).unwrap();
}

#[test]
fn one_collector_per_run() {
    let (root, run) = scratch("lock");
    let c = Collector::open(&run, None).unwrap();
    let e = Collector::open(&run, None).unwrap_err();
    assert!(matches!(e, openswarm_collector::Error::Locked(_)), "{e}");
    drop(c);
    assert!(Collector::open(&run, None).is_ok());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_collector_exits_when_the_run_is_gone_or_idle() {
    use openswarm_collector::{run, End};
    let (root, dir) = scratch("idle");
    for d in DOCS_AT_START {
        fs::copy(fixtures().join(FIXTURE).join(d), dir.join(d)).unwrap();
    }
    let r = run(&dir, None, false, std::time::Duration::from_millis(300), Archive::Off).unwrap();
    assert_eq!(r.end, Some(End::Idle));
    fs::remove_dir_all(dir.join(LIVE_DIR)).unwrap();
    let gone = dir.clone();
    let t = std::thread::spawn(move || {
        run(&gone, None, false, std::time::Duration::from_secs(60), Archive::Off)
    });
    let cursor = dir.join(LIVE_DIR).join(CURSOR);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !cursor.exists() && !t.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let started = cursor.exists();
    // Remove the watched name atomically. Recursive deletion races the collector's atomic
    // publication of live files and can fail with DirectoryNotEmpty before the run disappears.
    let removed = fs::rename(&dir, root.join("removed"));
    let result = t.join();
    let cleaned = fs::remove_dir_all(&root);
    assert!(started, "collector never published its first cursor");
    removed.unwrap();
    cleaned.unwrap();
    let r = result.unwrap().unwrap();
    assert_eq!(r.end, Some(End::Gone));
}

fn metrics(run: &Path) -> Vec<Value> {
    fs::read_to_string(run.join(LIVE_DIR).join(METRICS))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Every line's lag is a whole, non-negative number of ms (p50 at most max), or null for both (no
/// timed line, or a catch-up).
fn assert_lags(m: &[Value]) {
    for l in m {
        let keys: Vec<&String> = l.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["appendedAt", "seqFrom", "seqTo", "lines", "bytes", "catchUp", "lagMs"],
            "{l}"
        );
        match (l["lagMs"]["p50"].as_i64(), l["lagMs"]["max"].as_i64()) {
            (Some(p50), Some(max)) => {
                assert!(0 <= p50 && p50 <= max, "{l}");
                assert_eq!(l["catchUp"], false, "{l}");
            }
            (None, None) => assert!(l["lagMs"]["p50"].is_null() && l["lagMs"]["max"].is_null()),
            _ => panic!("half a lag: {l}"),
        }
    }
}

#[test]
fn metrics_say_each_batch_and_its_lag() {
    use openswarm_collector::{collector::lag_counts, run};
    // --once on a copy of a sealed run recorded long ago: one batch, a catch-up, no lag
    let (root, dir) = scratch("metrics-once");
    copy_all(&dir);
    let r = run(&dir, None, true, std::time::Duration::from_secs(60), Archive::Off).unwrap();
    let m = metrics(&dir);
    assert_eq!(m.len(), 1, "one batch");
    assert_lags(&m);
    let stream = read_stream(&dir);
    let len = fs::metadata(dir.join(LIVE_DIR).join(STREAM)).unwrap().len();
    assert_eq!(
        (m[0]["seqFrom"].as_u64(), m[0]["seqTo"].as_u64(), m[0]["lines"].as_u64()),
        (Some(1), Some(r.seq), Some(stream.len() as u64))
    );
    assert_eq!(m[0]["bytes"].as_u64(), Some(len));
    assert_eq!((&m[0]["catchUp"], &m[0]["lagMs"]["max"]), (&json!(true), &Value::Null));
    let cursor = read_json(&dir.join(LIVE_DIR).join(CURSOR));
    assert_eq!(cursor["appendedAt"], m[0]["appendedAt"]);
    let _ = fs::remove_dir_all(&root);

    // never counted: the edge's requests (t is the request's start) and what the seal derives
    // (t is the manifest's)
    let built = pipeline::build(&fixtures().join(FIXTURE)).unwrap();
    let edge: Vec<&Event> = built.iter().filter(|e| e.kind == "edge.request").collect();
    let sealed: Vec<&Event> = built.iter().filter(|e| e.from_seal).collect();
    assert!(!edge.is_empty() && edge.iter().all(|e| !lag_counts(e)));
    assert!(sealed.iter().any(|e| e.kind == "vm.state"), "the fixture's stops come from its seal");
    assert!(sealed.iter().all(|e| matches!(e.kind.as_str(), "vm.state" | "svc.state")));
    assert!(sealed.iter().all(|e| !lag_counts(e)));

    // a live run: one line per step that appended, contiguous seqs, a lag, the cursor at the last.
    // The whole run, not the 60 s trim: the trim's final.json closes 240 s after its last line, so
    // its close would land in the simulated clock's future.
    let (root, dir) = scratch("metrics-live");
    let mut c = Collector::open(&dir, None).unwrap();
    let mut batches = 0;
    grow_from(&fixtures().join("nanocodex-5-full"), &dir, 2_000, |now| {
        if c.step(now).unwrap().events > 0 {
            batches += 1;
        }
    });
    let m = metrics(&dir);
    assert!(batches > 1);
    assert_eq!(m.len(), batches);
    assert_lags(&m);
    assert!(m.iter().all(|l| l["catchUp"] == false), "followed live");
    assert!(m.iter().any(|l| l["lagMs"]["max"].is_i64()));
    let mut next = 1;
    for l in &m {
        assert_eq!(l["seqFrom"].as_u64(), Some(next), "{l}");
        next = l["seqTo"].as_u64().unwrap() + 1;
    }
    assert_eq!(next - 1, c.seq());
    let cursor = read_json(&dir.join(LIVE_DIR).join(CURSOR));
    assert_eq!(cursor["appendedAt"], m.last().unwrap()["appendedAt"]);
    drop(c);
    // a torn last line is dropped on restart, the whole lines kept
    let path = dir.join(LIVE_DIR).join(METRICS);
    let whole = fs::read(&path).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"appendedAt\":17")
        .unwrap();
    drop(Collector::open(&dir, None).unwrap());
    assert_eq!(fs::read(&path).unwrap(), whole);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_metrics_write_that_fails_never_stops_the_collector() {
    use openswarm_collector::{run, End};
    let (root, dir) = scratch("metrics-fail");
    copy_all(&dir);
    // metrics.jsonl cannot be opened for appending: a directory in its place
    fs::create_dir_all(dir.join(LIVE_DIR).join(METRICS)).unwrap();
    let r = run(&dir, None, false, std::time::Duration::from_secs(60), Archive::Off).unwrap();
    assert_eq!(r.end, Some(End::Sealed));
    assert_eq!(read_stream(&dir).len() as u64, r.seq);
    let _ = fs::remove_dir_all(&root);
}

/// Equal as JSON, allowing the historical reference's float encoding within 1e-9.
fn same(a: &Value, b: &Value, path: &str, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for k in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
                match (x.get(k), y.get(k)) {
                    (Some(p), Some(q)) => same(p, q, &format!("{path}.{k}"), out),
                    (p, q) => out.push(format!("{path}.{k}: {p:?} vs {q:?}")),
                }
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                same(p, q, &format!("{path}[{i}]"), out);
            }
        }
        (Value::Number(p), Value::Number(q)) if p.is_f64() || q.is_f64() => {
            if (p.as_f64().unwrap() - q.as_f64().unwrap()).abs() > 1e-9 {
                out.push(format!("{path}: {p} vs {q}"));
            }
        }
        _ if a != b => out.push(format!("{path}: {a} vs {b}")),
        _ => {}
    }
}

/// SPEC §5.4: the viewer's reducer is normative. `GET /v1/runs/{rid}` for the whole of
/// nanocodex-5-20261014t033949z (`tests/fixtures/nanocodex-5-full`, trim.py with 0) built here
/// equals the reference tap's (`nanocodex-5-full.reference.json`, a copy of
/// ~/openswarm-viz/docs/snapshot-nanocodex-5.json: the row with `snapshot`, minus `recent` and
/// monetary estimates removed from the current API), apart
/// from what is listed and why:
///
/// - `digest`: the reference's is over its bundle's manifest, this one over the run manifest's file
///   table (the bundle lane will make them one);
/// - `plan.concurrent`, `plan.x_host`, `sealed.overlapped`: the reference's host and the other runs
///   on it when it built this (the reference file predates the ruling that the snapshot's plan
///   restores `host`);
/// - rulings after the reference file was written: `plan.synthesized: true`, `episode.n: 1`, the
///   standings rows' `value` (the reference says `score`), and the replay phase from replay.json
///   appearing (so `head` is one more);
/// - `rid`: the reference's is the run's name; a run recorded before rids were minted is now
///   `imp-<digest>` (ADR-0006, #8 A1), while `name` stays the run's name and is compared; the
///   synthesized plan's `sourceName`, which carries that name, postdates the reference;
/// - the row's `tokensIn` and `tokensOut` (LIVE_API §3.2, #8 A7) postdate the reference; they are
///   checked against the sum over `spend.jsonl` instead.
#[test]
fn the_get_body_equals_the_reference_reducers() {
    let (root, run) = scratch("reference");
    for e in fs::read_dir(fixtures().join("nanocodex-5-full")).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), run.join(e.file_name())).unwrap();
    }
    // the reference's rid is the recorded run's name
    let named = root.join("nanocodex-5-20261014t033949z");
    fs::rename(&run, &named).unwrap();
    let mut c = Collector::open(&named, None).unwrap();
    c.step(0).unwrap();
    assert!(c.done());
    let mut mine = read_json(&named.join(LIVE_DIR).join(ROW));
    let mut snap = read_json(&named.join(LIVE_DIR).join(SNAPSHOT));
    snap.as_object_mut().unwrap().remove("recent");
    // the snapshot written is the reduction of the stream written
    let stream = read_stream(&named);
    let mut reduced = reduce(c.rid(), "local", &stream).to_json();
    reduced.as_object_mut().unwrap().remove("recent");
    assert_eq!(reduced, snap);
    mine["snapshot"] = snap;
    let mut want = read_json(&fixtures().join("nanocodex-5-full.reference.json"));
    // the listed exceptions
    let digest = mine["digest"].as_str().unwrap().to_string();
    assert!(
        digest.starts_with("sha256:") && mine["snapshot"]["sealed"]["digest"] == digest.as_str()
    );
    for v in [&mut mine, &mut want] {
        v.as_object_mut().unwrap().remove("digest");
        let s = &mut v["snapshot"];
        s["sealed"].as_object_mut().unwrap().remove("digest");
        s["sealed"].as_object_mut().unwrap().remove("overlapped");
        for k in ["concurrent", "x_host", "host", "synthesized", "sourceName"] {
            s["plan"].as_object_mut().unwrap().remove(k);
        }
        for a in s["agents"].as_object_mut().unwrap().values_mut() {
            if let Some(ep) = a["episode"].as_object_mut() {
                ep.remove("n");
            }
        }
        for r in s["world"]["standings"].as_array_mut().unwrap() {
            let r = r.as_object_mut().unwrap();
            if let Some(x) = r.remove("score") {
                r.insert("value".into(), x);
            }
        }
    }
    assert_eq!(mine["snapshot"]["head"].as_u64(), want["snapshot"]["head"].as_u64().map(|h| h + 1));
    want["snapshot"]["head"] = mine["snapshot"]["head"].clone();
    let (tin, tout) = token_sums(&named.join("spend.jsonl"));
    assert!(tin > 0 && tout > 0);
    let row = mine.as_object_mut().unwrap();
    assert_eq!(
        (row.remove("tokensIn"), row.remove("tokensOut")),
        (Some(json!(tin)), Some(json!(tout))),
        "the sealed row's token totals are the sum over the run's calls"
    );
    let imported = format!("imp-{}", digest.strip_prefix("sha256:").unwrap());
    assert_eq!(mine["rid"], imported);
    assert_eq!(mine["snapshot"]["rid"], imported);
    assert_eq!(mine["name"], "nanocodex-5-20261014t033949z");
    for v in [&mut mine, &mut want] {
        v["rid"] = Value::Null;
        v["snapshot"]["rid"] = Value::Null;
    }
    let mut diffs = Vec::new();
    same(&mine, &want, "", &mut diffs);
    assert!(diffs.is_empty(), "{diffs:#?}");
    drop(c);
    fs::remove_dir_all(&root).unwrap();
}

/// The run digest of the fixture's manifest, as `golden_kind_counts` checks it.
const FIXTURE_DIGEST_HEX: &str = "846b543be0a9d12ccd158bf3eb426ec723d11a8767e0732b1003b867667331f4";

/// ADR-0006, #8 A1: the plan's `rid` is the run's id on every event, the row and the snapshot,
/// `sourceName` is the row's `name`, and a restarted collector keeps the same rid from its cursor.
#[test]
fn the_plans_rid_names_every_event_the_row_and_the_snapshot() {
    let (root, run) = scratch("rid");
    copy_all(&run);
    let rid = "01K7P8Q4F3ZV8X2J9NBW6T5RCD";
    let mut plan =
        openswarm_collector::plan::read(&run, openswarm_collector::source::Layout::Dev).unwrap().v;
    plan["rid"] = rid.into();
    plan["sourceName"] = "nanocodex-5-20261014t033949z".into();
    plan["atMs"] = read_json(&run.join("config.json"))["clock"]["epochMs"].clone();
    fs::write(run.join("plan.json"), plan.to_string()).unwrap();
    let mut c = Collector::open(&run, None).unwrap();
    assert_eq!(c.rid(), FIXTURE, "the directory's name until the plan is read");
    c.step(0).unwrap();
    assert!(c.done());
    assert_eq!(c.rid(), rid);
    let lines: Vec<Value> = fs::read_to_string(run.join(LIVE_DIR).join(STREAM))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!lines.is_empty() && lines.iter().all(|l| l["rid"] == rid), "every envelope");
    // the plan's own `rid` collides with the envelope's and is kept as `x_rid`, equal to it
    assert_eq!(lines[0]["x_rid"], rid);
    let row = read_json(&run.join(LIVE_DIR).join(ROW));
    assert_eq!(
        (row["rid"].as_str(), row["name"].as_str()),
        (Some(rid), Some("nanocodex-5-20261014t033949z"))
    );
    let snap = read_json(&run.join(LIVE_DIR).join(SNAPSHOT));
    assert_eq!((snap["rid"].as_str(), snap["plan"]["rid"].as_str()), (Some(rid), Some(rid)));
    assert_eq!(read_json(&run.join(LIVE_DIR).join(CURSOR))["pipeline"]["rid"], rid);
    drop(c);
    let again = Collector::open(&run, None).unwrap();
    assert_eq!(again.rid(), rid, "a restart takes the rid from the cursor");
    drop(again);
    fs::remove_dir_all(&root).unwrap();
}

/// A run recorded before rids were minted (no `rid` in its plan, a manifest already there) is
/// `imp-` plus its record digest, the same digest `run.sealed` carries; its name is unchanged.
#[test]
fn an_imported_run_is_imp_plus_its_record_digest() {
    let (root, run) = scratch("imported");
    copy_all(&run);
    let mut c = Collector::open(&run, None).unwrap();
    c.step(0).unwrap();
    assert!(c.done());
    assert_eq!(c.rid(), format!("imp-{FIXTURE_DIGEST_HEX}"));
    let row = read_json(&run.join(LIVE_DIR).join(ROW));
    assert_eq!(row["rid"], format!("imp-{FIXTURE_DIGEST_HEX}"));
    assert_eq!(row["name"], FIXTURE);
    assert_eq!(row["digest"], format!("sha256:{FIXTURE_DIGEST_HEX}"));
    drop(c);
    // followed live from before its manifest existed (an older binary's run), the rid is the
    // directory's name and stays so at the seal
    let (root2, run2) = scratch("imported-live");
    let mut c = Collector::open(&run2, None).unwrap();
    grow(&run2, 5_000, |now| {
        c.step(now).unwrap();
    });
    assert!(c.done());
    assert_eq!(c.rid(), FIXTURE);
    assert_eq!(read_json(&run2.join(LIVE_DIR).join(ROW))["rid"], FIXTURE);
    drop(c);
    fs::remove_dir_all(&root).unwrap();
    fs::remove_dir_all(&root2).unwrap();
}

/// What a run's record names that must never reach the bundle, read from the record itself: the
/// gateway's `key_file`, the spec's `[gateway] key_file`, the manifest's observer endpoint and
/// every `.sock` path any record file mentions. Each is asserted present in the record first, so
/// the screening test cannot pass vacuously.
fn record_secrets(run: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let gateway = read_json(&run.join("gateway.json"));
    out.push(
        gateway["key_file"].as_str().expect("the fixture's gateway names a key file").to_string(),
    );
    let spec = fs::read_to_string(run.join("spec.toml")).unwrap();
    let spec_key = spec
        .lines()
        .find_map(|l| l.trim().strip_prefix("key_file").and_then(|r| r.split('"').nth(1)))
        .expect("the fixture's spec names a key file");
    out.push(spec_key.to_string());
    let manifest = read_json(&run.join("manifest.json"));
    out.push(
        manifest["observer"]
            .as_str()
            .expect("the fixture's manifest names the observer")
            .to_string(),
    );
    for e in fs::read_dir(run).unwrap() {
        let text = fs::read_to_string(e.unwrap().path()).unwrap_or_default();
        for tok in text.split(|c: char| c.is_whitespace() || c == '"' || c == ',') {
            let t = tok.trim_end_matches(':');
            if t.ends_with(".sock") && !out.contains(&t.to_string()) {
                out.push(t.to_string());
            }
        }
    }
    assert!(out.iter().filter(|s| s.ends_with(".sock")).count() >= 2, "{out:?}");
    let record: String = fs::read_dir(run)
        .unwrap()
        .filter_map(|e| fs::read_to_string(e.unwrap().path()).ok())
        .collect();
    for s in &out {
        assert!(record.contains(s), "{s} is not in the record: the check would be vacuous");
    }
    out
}

/// With archiving off (no `archive` in the plan, or `Archive::Off`), a sealed run gets no
/// `archive/` directory and nothing else changes.
#[test]
fn archiving_off_writes_no_bundle() {
    let (root, run) = scratch("no-archive");
    copy_all(&run);
    let mut c = Collector::open(&run, None).unwrap();
    c.step(0).unwrap();
    assert!(c.done() && c.bundle().is_none());
    assert!(!run.join("archive").exists());
    // coverage.json is as before: no partial label without archiving (#8 A13)
    let cov = read_json(&run.join(LIVE_DIR).join("coverage.json"));
    assert!(cov.get("partial").is_none() && cov.get("failure").is_none(), "{cov}");
    drop(c);
    let (root2, run2) = scratch("archive-off");
    copy_all(&run2);
    let mut c = Collector::open_with(&run2, None, Archive::Off).unwrap();
    c.step(0).unwrap();
    assert!(c.done() && !run2.join("archive").exists());
    drop(c);
    fs::remove_dir_all(&root).unwrap();
    fs::remove_dir_all(&root2).unwrap();
}

/// ADR-0006, #8 A2: with archiving on, a sealed run has `archive/bundle.tar.zst`: a deterministic
/// zstd ustar whose members come in the fixed order with `bundle.json` last, whose `stream.jsonl`
/// is byte for byte the committed live stream, whose every member's sha256 and size match
/// `bundle.json`, whose headers are mode 0644, uid and gid 0 and the seal time, which ends at the
/// two zero blocks, and which two builds of the same run give byte for byte.
#[test]
fn the_archive_bundle_is_deterministic_and_complete() {
    let (root, run) = scratch("bundle");
    copy_all(&run);
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    c.step(0).unwrap();
    assert!(c.done());
    let path = c.bundle().expect("a bundle").to_path_buf();
    assert_eq!(path, run.join("archive").join("bundle.tar.zst"));
    drop(c);
    let tar_bytes = bundle::read_tar(&path).unwrap();
    let members = tar::untar(&tar_bytes).unwrap();
    let names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(&names[..4], &["plan.json", "stream.jsonl", "row.json", "snapshot.json"]);
    assert_eq!(names.last(), Some(&"bundle.json"));
    let verify_at = names.iter().position(|n| *n == "verify/replay.json").unwrap();
    let record_at = names.iter().position(|n| *n == "record/spec.toml").unwrap();
    assert!(verify_at < record_at, "verifiers before the record: {names:?}");
    for want in
        ["verify/replay.json", "record/manifest.json", "record/inputs.jsonl", "record/events.jsonl"]
    {
        assert!(names.contains(&want), "{want} in {names:?}");
    }
    assert!(!names.iter().any(|n| n.starts_with("records/") || n.contains("bodies")), "{names:?}");
    // the live data, final: the stream byte for byte up to the cursor
    let live = run.join(LIVE_DIR);
    let by_name = |n: &str| members.iter().find(|(m, _)| m == n).map(|(_, b)| b.clone()).unwrap();
    assert_eq!(by_name("stream.jsonl"), fs::read(live.join(STREAM)).unwrap());
    assert_eq!(by_name("row.json"), fs::read(live.join(ROW)).unwrap());
    assert_eq!(by_name("verify/replay.json"), fs::read(run.join("replay.json")).unwrap());
    // the table
    let table: Value = serde_json::from_slice(&by_name("bundle.json")).unwrap();
    assert_eq!(table["schema"], "openswarm.bundle/2");
    assert_eq!(table["receipts"], Value::Null, "a development run has no lifecycle receipts");
    // a completed run is not partial (#8 A13)
    assert_eq!((&table["partial"], &table["failure"]), (&json!(false), &Value::Null));
    let row = read_json(&live.join(ROW));
    assert_eq!(
        (table["rid"].clone(), table["sourceName"].clone()),
        (row["rid"].clone(), row["name"].clone())
    );
    assert_eq!(
        (table["digest"].clone(), table["sealedAt"].clone()),
        (row["digest"].clone(), row["sealed"].clone())
    );
    let listed = table["members"].as_array().unwrap();
    assert_eq!(listed.len(), members.len() - 1, "every member but bundle.json");
    for (entry, (name, bytes)) in listed.iter().zip(&members) {
        assert_eq!(entry["name"], name.as_str());
        assert_eq!(entry["size"].as_u64(), Some(bytes.len() as u64));
        use sha2::Digest as _;
        let sha = format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)));
        assert_eq!(entry["sha256"], sha, "{name}");
    }
    assert_eq!(table["members"][1]["schema"], "openswarm.events/1");
    // a record member's schema is the record format's id as a string, from config.json's
    // `recordFormat` (`null` for this fixture, recorded before the declaration existed)
    let spec_member = listed.iter().find(|m| m["name"] == "record/spec.toml").unwrap();
    let f = &read_json(&run.join("config.json"))["recordFormat"];
    let want = match (f["name"].as_str(), f["version"].as_u64()) {
        (Some(n), Some(v)) => Value::from(format!("{n}/{v}")),
        _ => Value::Null,
    };
    assert_eq!(spec_member["schema"], want, "the record format's id, a string");
    assert!(
        listed.iter().all(|m| m["schema"].is_string() || m["schema"].is_null()),
        "every schema is a string or null"
    );
    assert_eq!(
        table["records"]["inputs.jsonl"],
        read_json(&run.join("manifest.json"))["files"]["inputs.jsonl"]
    );
    assert!(table["bundleDigest"].as_str().unwrap().starts_with("sha256:"));
    let reps = table["screening"]["replacements"].as_array().unwrap();
    assert!(
        reps.iter().any(|r| r["member"] == "record/gateway.json" &&
            r["key"] == "key_file" &&
            r["kind"] == "path"),
        "{reps:?}"
    );
    assert!(reps.iter().any(|r| r["member"] == "record/manifest.json"), "{reps:?}");
    // the headers: mode 0644, uid and gid 0, the seal time, no user names
    let sealed_s = row["sealed"].as_u64().unwrap() / 1000;
    assert_eq!(&tar_bytes[100..108], b"0000644\0");
    assert_eq!(&tar_bytes[108..116], b"0000000\0");
    assert_eq!(&tar_bytes[116..124], b"0000000\0");
    assert_eq!(&tar_bytes[136..148], format!("{sealed_s:011o}\0").as_bytes());
    assert!(tar_bytes[265..297].iter().all(|&b| b == 0));
    // a run opened again finds its bundle and leaves it as it is
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    c.step(0).unwrap();
    assert_eq!(c.bundle(), Some(path.as_path()));
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
    drop(c);
    // the same sealed run (its record and final live data) written again gives the same bytes
    let first = fs::read(&path).unwrap();
    fs::remove_dir_all(run.join("archive")).unwrap();
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    c.step(0).unwrap();
    assert_eq!(fs::read(c.bundle().unwrap()).unwrap(), first, "deterministic");
    drop(c);
    fs::remove_dir_all(&root).unwrap();
}

/// #8 A2's screening test: the bundle carries none of the run's key paths, socket paths or the
/// observer endpoint, and nothing shaped like a provider key; the record members that named them
/// carry the token instead, and the record's other host paths (the world program's argv) stay.
#[test]
fn the_bundle_carries_no_key_socket_or_endpoint_paths() {
    let (root, run) = scratch("screened");
    copy_all(&run);
    // a provider-key-shaped token planted in the record, so the key rule is exercised too
    let planted = "sk-test-PLANTED0123456789abcdef";
    let mut spec = fs::read_to_string(run.join("spec.toml")).unwrap();
    spec.push_str(&format!("# a pasted key: {planted}\n"));
    fs::write(run.join("spec.toml"), spec).unwrap();
    let secrets = record_secrets(&run);
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    c.step(0).unwrap();
    let tar_bytes = bundle::read_tar(c.bundle().unwrap()).unwrap();
    drop(c);
    let text = String::from_utf8_lossy(&tar_bytes);
    for secret in &secrets {
        assert!(!text.contains(secret.as_str()), "{secret} is in the bundle");
    }
    assert!(
        !text.contains(planted) && !text.contains("sk-"),
        "a key-shaped string is in the bundle"
    );
    let members = tar::untar(&tar_bytes).unwrap();
    let spec_member =
        String::from_utf8(members.iter().find(|(n, _)| n == "record/spec.toml").unwrap().1.clone())
            .unwrap();
    assert!(spec_member.contains("# a pasted key: <redacted:key>"), "{spec_member}");
    let gateway: Value = serde_json::from_slice(
        &members.iter().find(|(n, _)| n == "record/gateway.json").unwrap().1,
    )
    .unwrap();
    assert_eq!(gateway["key_file"], "<redacted:path>");
    let manifest = String::from_utf8(
        members.iter().find(|(n, _)| n == "record/manifest.json").unwrap().1.clone(),
    )
    .unwrap();
    assert!(manifest.contains("<redacted:path>: removed"), "the stop proofs keep their verdicts");
    assert!(manifest.contains("/home/operator/.local/bin/uv"), "an ordinary host path stays");
    // a verifier's result naming no such path is the record's bytes; one naming a socket keeps
    // its verdict around the token
    assert_eq!(
        members.iter().find(|(n, _)| n == "verify/replay.json").unwrap().1,
        fs::read(run.join("replay.json")).unwrap()
    );
    let cleanup: Value = serde_json::from_slice(
        &members.iter().find(|(n, _)| n == "verify/cleanup.json").unwrap().1,
    )
    .unwrap();
    let stops = cleanup["stops"].to_string();
    assert!(stops.contains("<redacted:path>: removed") && !stops.contains(".sock"), "{stops}");
    fs::remove_dir_all(&root).unwrap();
}

/// The plan decides by default: `archive.enabled` true in `plan.json` gets a bundle without
/// `calls/` when `archive.bodies` is false; false gets none.
#[test]
fn the_plan_turns_archiving_on() {
    for (enabled, bodies) in [(true, false), (false, true)] {
        let (root, run) = scratch(&format!("plan-archive-{enabled}"));
        copy_all(&run);
        let mut plan =
            openswarm_collector::plan::read(&run, openswarm_collector::source::Layout::Dev)
                .unwrap()
                .v;
        plan["rid"] = "01M52HXAJ0BRMJXDQH542GA5Y2".into();
        plan["sourceName"] = FIXTURE.into();
        plan["archive"] = json!({"enabled": enabled, "bodies": bodies});
        plan["atMs"] = read_json(&run.join("config.json"))["clock"]["epochMs"].clone();
        fs::write(run.join("plan.json"), plan.to_string()).unwrap();
        let mut c = Collector::open(&run, None).unwrap();
        c.step(0).unwrap();
        assert!(c.done());
        assert_eq!(c.bundle().is_some(), enabled);
        if enabled {
            let members = tar::untar(&bundle::read_tar(c.bundle().unwrap()).unwrap()).unwrap();
            assert!(members.iter().all(|(n, _)| !n.starts_with("calls/")));
            let table: Value = serde_json::from_slice(&members.last().unwrap().1).unwrap();
            assert_eq!(table["rid"], "01M52HXAJ0BRMJXDQH542GA5Y2");
            assert_eq!(table["members"][0]["schema"], "openswarm.plan/1");
        }
        drop(c);
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn every_event_points_at_its_record_line() {
    let (root, run) = scratch("src");
    copy_all(&run);
    let ran = openswarm_collector::run(
        &run,
        None,
        true,
        std::time::Duration::from_secs(5),
        Archive::Plan,
    )
    .unwrap();
    assert_eq!(ran.end, Some(openswarm_collector::End::Sealed));
    let events = read_stream(&run);
    let mut files = BTreeMap::<String, u64>::new();
    for e in &events {
        let (file, _) = common::resolve(&run, e);
        *files.entry(file).or_default() += 1;
    }
    // every record that maps to an event is pointed at, by number or by line
    for f in [
        "config.json",
        "facts.jsonl",
        "timings.jsonl",
        "probes.jsonl",
        "inputs.jsonl",
        "events.jsonl",
        "stats.jsonl",
        "spend.jsonl",
        "access.jsonl",
        "final.json",
        "replay.json",
        "manifest.json",
    ] {
        assert!(files.contains_key(f), "no event points at {f}: {files:?}");
    }
    // a source number is kept as the pointer; the line is added only where there is none
    let world = events.iter().find(|e| e.kind == "world.msg").unwrap();
    assert_eq!(world.src["file"], "events.jsonl");
    assert!(world.src.contains_key("n") && !world.src.contains_key("line"));
    let edge = events.iter().find(|e| e.kind == "edge.request").unwrap();
    assert_eq!(edge.src["file"], "access.jsonl");
    assert!(edge.src.contains_key("req"), "the request id stays beside the line");
    let _ = fs::remove_dir_all(root);
}

/// No null anywhere in `v`.
fn no_null(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Object(m) => m.values().all(no_null),
        Value::Array(a) => a.iter().all(no_null),
        _ => true,
    }
}

/// #8 A5 on a development run: the bundle's `provenance.json` (`openswarm.provenance/1`) names
/// what the run ran on from the record alone: the binary from the manifest, the world's entry and
/// source digest from `world.json`, the spec digest from the manifest's table, the image and its
/// digest kind, the machine and the lock's sha256 from the manifest, every agent's client, the
/// model it asked for and the models the gateway served, and the trial manifest's digest. Nothing
/// a development run lacks (a kit, firecracker) appears, and nothing is null.
#[test]
fn the_dev_bundle_carries_provenance_from_the_record() {
    use sha2::Digest as _;
    let (root, run) = scratch("provenance");
    copy_all(&run);
    let mut manifest = read_json(&run.join("manifest.json"));
    let lock = format!("sha256:{}", "1".repeat(64));
    manifest["host"] = json!({"os": "macos", "kernel": "25.0.0", "arch": "aarch64", "cpu": "Apple M4", "cpus": 10});
    manifest["lock"] = json!({ "sha256": lock });
    // the seal linked the image to its build's launch-manifest digest (the build's inputs.json)
    let launches = format!("sha256:{}", "2".repeat(64));
    manifest["sandbox"]["image"]["launchesDigest"] = json!(launches);
    fs::write(run.join("manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
    let bench = b"{\"schema\":\"openswarm.benchmark/1\",\"campaign\":\"c-1\",\"trial\":\"t-1\",\"role\":\"baseline\"}\n";
    fs::write(run.join("benchmark.json"), bench).unwrap();
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    c.step(0).unwrap();
    let path = c.bundle().expect("a bundle").to_path_buf();
    drop(c);
    let members = tar::untar(&bundle::read_tar(&path).unwrap()).unwrap();
    let names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
    let at =
        names.iter().position(|n| *n == "provenance.json").unwrap_or_else(|| panic!("{names:?}"));
    assert!(at < names.iter().position(|n| *n == "verify/replay.json").unwrap(), "{names:?}");
    let p: Value = serde_json::from_slice(&members[at].1).unwrap();
    let table: Value = serde_json::from_slice(&members.last().unwrap().1).unwrap();
    let entry =
        table["members"].as_array().unwrap().iter().find(|m| m["name"] == "provenance.json");
    assert_eq!(entry.unwrap()["schema"], "openswarm.provenance/1");
    assert!(no_null(&p), "{p}");
    let row = read_json(&run.join(LIVE_DIR).join(ROW));
    assert_eq!(
        (&p["schema"], &p["rid"], &p["sourceName"], &p["layout"]),
        (&json!("openswarm.provenance/1"), &row["rid"], &row["name"], &json!("dev"))
    );
    assert_eq!(p["openswarm"]["version"], manifest["openswarm"]["version"]);
    assert_eq!(p["openswarm"]["commit"], manifest["openswarm"]["commit"]);
    assert_eq!(p["openswarm"]["sha256"], manifest["binaries"]["openswarm"]["sha256"]);
    let world = read_json(&run.join("world.json"));
    assert_eq!(p["world"]["name"], "commons");
    assert_eq!(p["world"]["entry"], "commons");
    assert_eq!(p["world"]["sourceSha256"], world["source_sha256"]);
    assert_eq!(p["world"]["specSha256"], manifest["files"]["spec.toml"]);
    assert_eq!(p["world"]["seed"], 3);
    assert_eq!(p["image"]["digest"], manifest["sandbox"]["image"]["digest"]);
    assert_eq!(p["image"]["digestOf"], "oci-manifest");
    assert_eq!(p["image"]["launchesDigest"], launches, "the identity a native run records");
    assert_eq!(p["host"], manifest["host"]);
    assert_eq!(p["lock"]["sha256"], lock);
    let agents = p["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 5);
    assert!(agents.iter().all(|a| a["client"]["name"] == "nanocodex"), "{agents:?}");
    assert_eq!(agents[1]["agent"], "agent-2");
    assert_eq!(agents[1]["model"]["served"], json!(["gpt-6-luna"]));
    assert_eq!(p["agentsServedComplete"], true);
    let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(bench)));
    assert_eq!(
        p["benchmark"],
        json!({"sha256": digest, "campaign": "c-1", "trial": "t-1", "role": "baseline"})
    );
    for absent in ["kit", "vmm", "artifacts", "sdk"] {
        assert!(p.get(absent).is_none(), "a development run has no {absent}: {p}");
    }
    let kinds: Vec<&str> =
        p["components"].as_array().unwrap().iter().filter_map(|c| c["kind"].as_str()).collect();
    for k in ["openswarm", "lock", "world-source", "spec", "image", "image-launches", "benchmark"] {
        assert!(kinds.contains(&k), "{k} in {kinds:?}");
    }
    assert!(p["components"].as_array().unwrap().iter().all(|c| {
        c["digest"].as_str().is_some_and(|d| d.len() == 71 && d.starts_with("sha256:"))
    }));
    fs::remove_dir_all(&root).unwrap();
}

/// The table of a bundle file.
fn bundle_table(path: &Path) -> Value {
    let members = tar::untar(&bundle::read_tar(path).unwrap()).unwrap();
    let (_, b) = members.iter().find(|(n, _)| n == "bundle.json").unwrap();
    serde_json::from_slice(b).unwrap()
}

/// #8 A13: a run that ended without a seal (killed mid-play: no manifest, no replay, no final
/// state) still gets a bundle when the collector is told the run ended (`finish`, `--final`):
/// the same allowlisted, screened members of what was recorded, `partial` with the `unsealed`
/// failure, `sealedAt` null, every member's mtime the pack time; `coverage.json` says the same.
/// Without `finish` (a follower's poll) an unsealed run gets nothing.
#[test]
fn a_run_killed_mid_play_gets_a_partial_bundle_at_its_end() {
    let (root, run) = scratch("partial");
    copy_all(&run);
    let secrets = record_secrets(&run);
    for f in ["manifest.json", "replay.json", "final.json"] {
        fs::remove_file(run.join(f)).unwrap();
    }
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    c.step(0).unwrap();
    assert!(!c.done() && c.bundle().is_none(), "a poll of an unsealed run packs nothing");
    let at = 1_792_161_000_000;
    assert!(!c.finish(at).unwrap(), "not sealed");
    let path = c.bundle().expect("a partial bundle").to_path_buf();
    drop(c);
    let table = bundle_table(&path);
    assert_eq!(table["schema"], "openswarm.bundle/2");
    assert_eq!(table["partial"], true);
    assert_eq!(table["failure"]["kind"], "unsealed");
    assert_eq!(table["failure"]["atMs"], at);
    assert!(table["failure"]["message"].is_string());
    assert_eq!(table["sealedAt"], Value::Null);
    let names: Vec<&str> =
        table["members"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
    for want in ["stream.jsonl", "row.json", "record/inputs.jsonl", "record/events.jsonl"] {
        assert!(names.contains(&want), "{want} in {names:?}");
    }
    assert!(!names.contains(&"record/manifest.json") && !names.contains(&"verify/replay.json"));
    // the screening is the sealed bundle's: the record's key paths never reach it
    let tar_bytes = bundle::read_tar(&path).unwrap();
    let text = String::from_utf8_lossy(&tar_bytes);
    for secret in secrets {
        assert!(!text.contains(&secret), "{secret} in the partial bundle");
    }
    assert_eq!(&tar_bytes[136..148], format!("{:011o}\0", at / 1000).as_bytes());
    // the stream is the committed live stream, byte for byte
    let members = tar::untar(&tar_bytes).unwrap();
    let stream = members.iter().find(|(n, _)| n == "stream.jsonl").unwrap();
    assert_eq!(stream.1, fs::read(run.join(LIVE_DIR).join(STREAM)).unwrap());
    let cov = read_json(&run.join(LIVE_DIR).join("coverage.json"));
    assert_eq!((&cov["partial"], &cov["failure"]), (&json!(true), &table["failure"]));
    assert_eq!(cov["archive"]["state"], "written");
    assert_eq!((&cov["archive"]["partial"], &cov["archive"]["at"]), (&json!(true), &json!(at)));
    fs::remove_dir_all(&root).unwrap();
}

/// #8 A13: a sealed run whose seal says it failed is partial with the seal's phase and reason,
/// timed at the seal; with archiving off nothing of this runs.
#[test]
fn a_sealed_failed_run_is_partial_with_its_first_failure() {
    let (root, run) = scratch("failed");
    copy_all(&run);
    let mut m = read_json(&run.join("manifest.json"));
    m["outcome"] = json!({"ok": false, "phase": "agent", "why": "agent-3 exited 1 after 3.9 s"});
    fs::write(run.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    assert!(c.finish(0).unwrap(), "sealed");
    let path = c.bundle().expect("a bundle").to_path_buf();
    drop(c);
    let table = bundle_table(&path);
    let row = read_json(&run.join(LIVE_DIR).join(ROW));
    assert_eq!(table["partial"], true);
    assert_eq!(
        table["failure"],
        json!({"kind": "agent", "message": "agent-3 exited 1 after 3.9 s", "atMs": row["sealed"]})
    );
    assert_eq!(table["sealedAt"], row["sealed"]);
    let cov = read_json(&run.join(LIVE_DIR).join("coverage.json"));
    assert_eq!((&cov["partial"], &cov["failure"]), (&json!(true), &table["failure"]));
    fs::remove_dir_all(&root).unwrap();
}

/// #8 A13, R9: with archiving off, `finish` (`collector --final`) on an unsealed run writes
/// exactly what a `--once` poll writes, byte for byte, and no `archive/`.
#[test]
fn with_archiving_off_final_is_once_byte_for_byte() {
    let now = 1_792_161_000_000;
    let build = |name: &str, finish: bool| {
        let (root, run) = scratch(name);
        copy_all(&run);
        for f in ["manifest.json", "replay.json", "final.json"] {
            fs::remove_file(run.join(f)).unwrap();
        }
        let mut c = Collector::open(&run, None).unwrap();
        if finish {
            assert!(!c.finish(now).unwrap());
        } else {
            // what `openswarm_collector::run` does for `--once` on an unsealed run
            c.step(now).unwrap();
            c.write_coverage(now).unwrap();
        }
        assert!(c.bundle().is_none());
        drop(c);
        assert!(!run.join("archive").exists());
        (root, run)
    };
    let (root_a, once) = build("off-once", false);
    let (root_b, fin) = build("off-final", true);
    // every path under live/, recursively (calls/, state/ and perf/ too), relative to it
    fn tree(dir: &Path) -> Vec<PathBuf> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
            for e in fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                out.push(p.strip_prefix(base).unwrap().to_path_buf());
                if p.is_dir() {
                    walk(base, &p, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }
    let paths = tree(&once.join(LIVE_DIR));
    assert_eq!(paths, tree(&fin.join(LIVE_DIR)), "the same paths");
    assert!(paths.iter().any(|n| n.components().count() > 1), "the walk reaches subdirectories");
    // the batch's append time is the step's wall clock plus its elapsed time (the collector's
    // own lag measure), so it differs between any two builds; everything else is byte for byte
    fn masked(text: &str) -> Vec<Value> {
        fn drop_times(v: &mut Value) {
            if let Some(o) = v.as_object_mut() {
                o.remove("appendedAt");
                o.remove("lagMs");
                o.values_mut().for_each(drop_times);
            }
        }
        text.lines()
            .map(|l| {
                let mut v: Value = serde_json::from_str(l).unwrap();
                drop_times(&mut v);
                v
            })
            .collect()
    }
    for n in paths {
        let (a, b) = (once.join(LIVE_DIR).join(&n), fin.join(LIVE_DIR).join(&n));
        if !a.is_file() {
            assert!(!b.is_file(), "{n:?}");
            continue;
        }
        // perf/.sources.json is the projection's change key: the inodes and mtimes of the record
        // files it read, which differ between two copies of a run; never served (perf.rs)
        if n == Path::new("perf/.sources.json") {
            continue;
        }
        let (a, b) = (fs::read(&a).unwrap(), fs::read(&b).unwrap());
        if n == Path::new("cursor.json") || n == Path::new("metrics.jsonl") {
            let (a, b) = (String::from_utf8(a).unwrap(), String::from_utf8(b).unwrap());
            assert_eq!(masked(&a), masked(&b), "{n:?}");
        } else {
            assert!(a == b, "{n:?} differs");
        }
    }
    let cov = read_json(&fin.join(LIVE_DIR).join("coverage.json"));
    assert_eq!(cov["archive"]["state"], "pending", "as --once leaves it");
    fs::remove_dir_all(&root_a).unwrap();
    fs::remove_dir_all(&root_b).unwrap();
}

/// #8 A13: a second `finish` of an unsealed run already packed keeps the bundle's own label and
/// pack time (coverage.json and the push agree with the bundle), never a new one.
#[test]
fn a_second_final_keeps_the_bundles_pack_time() {
    let (root, run) = scratch("refinish");
    copy_all(&run);
    for f in ["manifest.json", "replay.json", "final.json"] {
        fs::remove_file(run.join(f)).unwrap();
    }
    let first = 1_792_161_000_000;
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    assert!(!c.finish(first).unwrap());
    let path = c.bundle().unwrap().to_path_buf();
    drop(c);
    let bytes = fs::read(&path).unwrap();
    let mut c = Collector::open_with(&run, None, Archive::On(bundle::Options::default())).unwrap();
    assert!(!c.finish(first + 60_000).unwrap());
    drop(c);
    assert_eq!(fs::read(&path).unwrap(), bytes, "the bundle is kept");
    let cov = read_json(&run.join(LIVE_DIR).join("coverage.json"));
    assert_eq!(cov["failure"]["atMs"], first);
    assert_eq!(cov["failure"], bundle_table(&path)["failure"]);
    assert_eq!(
        (&cov["archive"]["found"], &cov["archive"]["at"], &cov["archive"]["partial"]),
        (&json!(true), &json!(first), &json!(true))
    );
    fs::remove_dir_all(&root).unwrap();
}
