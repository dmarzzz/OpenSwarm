//! `openswarm play [WORLD|SPEC]`: the world author's loop and the check before a real run. The
//! world program plays against the real engine with scripted agents (each plays its view's
//! `stubMove` as soon as its rate allows) on a simulated clock: no edge, no sandboxes, no waiting.
//! An agent with nothing to play waits as a real agent would: until an event wakes it (its id, its
//! team or everyone), looking again after 1 s, 2 s, 4 s and then every 8 s meanwhile.
//! It plays the game twice, under `PYTHONHASHSEED` 0 and 1, and diffs every event and the final
//! state (a determinism verdict), then replays the first game's inputs through a fresh world (the
//! replay verdict) and prints the standings. A spec's knobs, teams, budget and channels are
//! played as written (`--agents` and `--seconds` override).
//!
//! Built-in and catalog worlds (pinned sources) run in a host subprocess. Any other world file
//! (your own world, a mod) runs in a Docker container with no network, a read-only root and no
//! privileges ([`crate::worldbox`]), never on this host; `--host-dev` imports it into a host
//! subprocess instead (your own code only, no Docker). The output says which.
//! (`openswarm world test` is the old name.)

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{anyhow, bail, Context as _, Result};
use openswarm_engine::{compare, Engine, Recorder, State};
use openswarm_proto::{Event, Input};
use openswarm_world_transport::{ProgramOptions, ProgramWorld};
use serde_json::{json, Map, Value};

use crate::{check, knobs, worldbox::WorldBox};

/// What `play` takes.
#[derive(Debug, Clone, Default)]
pub struct Opts {
    /// A spec (`*.toml`), a world (`market`, `mapnet`, `path/world.py:Class`), or `None` for
    /// `./openswarm.toml`.
    pub target: Option<String>,
    pub agents: Option<u32>,
    pub seconds: Option<f64>,
    pub policy: Option<String>,
    pub seed: Option<i64>,
    /// Simulated time between agent turns.
    pub step_ms: i64,
    /// Import a world file that is neither built-in nor in the catalog into a host subprocess.
    pub host_dev: bool,
    /// Write the game's record here (a new directory): spec, config, inputs, events, final state,
    /// the world's identity and the verdicts, sealed by a manifest of file digests, for
    /// `compare` and `repeat`.
    pub record: Option<PathBuf>,
}

/// The two Python hash seeds the game is played under.
pub const HASH_SEEDS: [u32; 2] = [0, 1];

/// What one game did.
#[derive(Debug, Clone)]
pub struct Played {
    pub accepted: u64,
    pub refused: u64,
    pub inputs: Vec<Input>,
    pub events: Vec<Event>,
    pub final_state: Value,
    pub standings: Vec<Value>,
    pub ms: u128,
}

/// The game to play: the engine config and the world program's command.
#[derive(Debug, Clone)]
pub struct Game {
    pub label: String,
    pub config: Value,
    pub argv: Vec<String>,
    pub agents: u32,
    pub seconds: f64,
    pub policy: String,
    pub knobs: Vec<String>,
    /// The spec played, when one was.
    pub spec: Option<PathBuf>,
    /// What the host computed about the world it plays: name, kind, bundle digest (catalog,
    /// file and mod worlds, as world-pack makes it), base lineage (a mod), SDK source digest.
    pub world: Value,
    /// Where the SDK came from: `dev` (a checkout, uv), `carried` (this binary's) or `installed`.
    pub via: String,
    /// A world file that is neither built-in nor in the catalog runs in this container.
    pub boxed: Option<WorldBox>,
}

fn is_spec(t: &str) -> bool {
    t.ends_with(".toml")
}

/// `teams` for `n` agents when `--agents` changes the spec's count.
fn scale_teams(teams: &Option<Value>, from: u32, n: u32) -> Result<Option<Value>> {
    match teams {
        Some(Value::String(s)) if s != "all" && from != n => {
            let k: u32 = s
                .to_ascii_lowercase()
                .split_once('x')
                .and_then(|(k, _)| k.trim().parse().ok())
                .unwrap_or(0);
            if k == 0 || !n.is_multiple_of(k) {
                bail!("--agents {n} does not split into the spec's teams {s:?}: pass a multiple of {k} or edit world.teams");
            }
            Ok(Some(json!(format!("{k}x{}", n / k))))
        }
        Some(Value::Object(_)) if from != n => {
            bail!("--agents {n}: the spec names its teams agent by agent; edit world.teams and agents.count instead")
        }
        t => Ok(t.clone()),
    }
}

/// Resolve what to play into a [`Game`]; a spec `check` refuses is refused here too (the screen).
pub fn game(o: &Opts) -> Result<std::result::Result<Game, check::Refusal>> {
    let target = match &o.target {
        Some(t) => t.clone(),
        None => check::spec_path(None)?.display().to_string(),
    };
    let target_arg = target.clone();
    let catalog = knobs::catalog()?;
    let hosts = knobs::world_hosts();
    let (world_name, base, mut config, agents, seconds, policy, knob_list) = if is_spec(&target) {
        let path = PathBuf::from(&target);
        let c = match check::check(&path, None, None)? {
            Ok(c) => c,
            Err(r) => return Ok(Err(r)),
        };
        let s = &c.plan.spec;
        let n = o.agents.unwrap_or(s.agents.count);
        let seconds = o.seconds.unwrap_or(s.world.duration_s);
        let policy =
            o.policy.clone().or_else(|| s.agents.policy.clone()).unwrap_or_else(|| "greedy".into());
        let w = &s.world;
        let mut cfg = Map::new();
        if let Some(seed) = o.seed.map(Value::from).or_else(|| w.seed.clone()) {
            cfg.insert("seed".into(), seed);
        }
        if let Some(t) = scale_teams(&w.teams, s.agents.count, n)? {
            cfg.insert("teams".into(), t);
        }
        for (k, v) in [("params", &w.params), ("budget", &w.budget), ("channels", &w.channels)] {
            if !v.is_empty() {
                cfg.insert(k.into(), json!(v));
            }
        }
        cfg.insert("standingsEveryS".into(), json!(w.standings_every_s));
        let knob_list = w.params.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let base = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        (w.name.clone(), base, cfg, n, seconds, policy, knob_list)
    } else {
        let mut cfg = Map::new();
        cfg.insert("seed".into(), json!(o.seed.unwrap_or(1)));
        let policy = o.policy.clone().unwrap_or_else(|| "greedy".into());
        (
            target,
            PathBuf::from("."),
            cfg,
            o.agents.unwrap_or(8),
            o.seconds.unwrap_or(60.0),
            policy,
            vec![],
        )
    };
    if !((1..=1000).contains(&agents) && seconds > 0.0 && seconds <= 86_400.0) {
        bail!("play takes 1..=1000 agents and (0, 86400] seconds");
    }
    let world = knobs::resolve(&world_name, &base, catalog.as_ref())?;
    // your own code runs in its container; a lab project's unedited copy of a catalog world is the
    // pinned source byte for byte and plays on the host as the catalog's does
    let copy_of = (world.kind == knobs::Kind::File)
        .then(|| world.dir().and_then(|d| crate::worldbox::catalog_copy_of(d, catalog.as_ref())))
        .flatten();
    let boxing = world.kind == knobs::Kind::File && !o.host_dev && copy_of.is_none();
    // a catalog key names the catalog's entry file; the record's resolver takes the file
    let target = match (&world.source, &world.class) {
        (Some(file), Some(class)) => format!("{}:{class}", file.display()),
        _ => world_name.clone(),
    };
    let rec = openswarm_record::world::resolve(&target, &base, &hosts)?;
    let kind = match &world.kind {
        knobs::Kind::Builtin => "builtin",
        knobs::Kind::Catalog(_) => "catalog",
        knobs::Kind::File => "file",
    };
    let mut identity = json!({"name": world_name, "kind": kind, "via": "play",
        "source_sha256": rec.source_sha256});
    if let knobs::Kind::Catalog(key) = &world.kind {
        identity["catalog"] = json!(key);
    }
    let via = rec.via.clone();
    let sdk = crate::worldbox::sdk_of(&hosts);
    let mut boxed = None;
    if boxing {
        let sdk =
            sdk.as_ref().ok_or_else(|| anyhow!("no world SDK to mount into the container"))?;
        let (file, class) = rec
            .target
            .rsplit_once(':')
            .ok_or_else(|| anyhow!("world {:?} has no class", rec.target))?;
        let b = WorldBox::for_file(sdk, Path::new(file), class)?;
        crate::worldbox::ready(&b.image).map_err(|e| {
            anyhow!(
                "{e:#}\nplay runs {world_name} (your own world) in a Docker container; or pass --host-dev \
                 to import it into a host subprocess (your own code only)"
            )
        })?;
        boxed = Some(b);
    }
    let mut argv = rec.argv;
    // a typed world's bundle (an untyped dev world plays from its file, with no bundle digest;
    // a mod must pack, since it plays only flattened)
    let is_mod = |d: &Path| {
        crate::resolved::read_manifest(&d.join("manifest.json"))
            .is_ok_and(|m| crate::mods::base_key(&m).is_some())
    };
    let packed = match world.dir().filter(|d| d.join("manifest.json").is_file()) {
        Some(dir) if is_mod(dir) => Some(crate::project::pack(dir)?),
        Some(dir) => crate::project::pack(dir).ok(),
        None => None,
    };
    if let Some(packed) = packed {
        let digest = crate::cas::digest(&packed.raw);
        identity["bundle_sha256"] = json!(digest);
        if let Some(b) = packed.base {
            // a code mod: the host program loads the flattened bundle (base + mod, one digest)
            // the way a world guest does (`openswarm.host --bundle DIR --entry M:C`), not the
            // mod's file, whose base module is not beside it
            identity["kind"] = json!("mod");
            identity["base"] = b;
            crate::cas::put(&packed.raw)
                .context("a mod plays from the content store: set HOME or OPENSWARM_CAS")?;
            let (bdir, entry) = crate::cas::unpack_bundle(&digest)?;
            if let (Some(b), Some(sdk)) = (boxed.as_mut(), sdk.as_ref()) {
                *b = WorldBox::for_bundle(sdk, &bdir, &entry);
            }
            argv.pop();
            argv.extend(["--bundle".into(), bdir.display().to_string(), "--entry".into(), entry]);
        } else if let (Some(b), Some(sdk)) = (boxed.as_mut(), sdk.as_ref()) {
            // in its container a typed world plays as its bundle, the bytes a world guest gets, so
            // its sibling modules import
            crate::cas::put(&packed.raw)
                .context("a world plays from the content store: set HOME or OPENSWARM_CAS")?;
            let (bdir, entry) = crate::cas::unpack_bundle(&digest)?;
            *b = WorldBox::for_bundle(sdk, &bdir, &entry);
        }
    }
    let names: Vec<String> = (1..=agents).map(|i| format!("agent-{i}")).collect();
    if openswarm_record::world::BUILTIN.contains(&world_name.as_str()) {
        config.insert("task".into(), json!(world_name));
    }
    config.insert("agents".into(), json!(names));
    config.insert("durationS".into(), json!(seconds));
    config.insert("stubMoves".into(), json!(true));
    config.insert(
        "policies".into(),
        names.iter().map(|a| (a.clone(), json!(policy))).collect::<Map<_, _>>().into(),
    );
    Ok(Ok(Game {
        via,
        label: match &copy_of {
            Some(key) => format!("{} (catalog world {key}, an unedited copy)", world.describe()),
            None => world.describe(),
        },
        config: Value::Object(config),
        argv,
        agents,
        seconds,
        policy,
        knobs: knob_list,
        spec: is_spec(&target_arg).then(|| PathBuf::from(&target_arg)),
        world: identity,
        boxed,
    }))
}

/// The world program's command under one hash seed: `-IB` (whose `-E` ignores `PYTHONHASHSEED`)
/// becomes `-sPB` (no user site, no script directory, no bytecode) and the environment pins the
/// seed and drops `PYTHONPATH`.
pub fn seeded_argv(argv: &[String], hash_seed: u32) -> Result<Vec<String>> {
    let env = openswarm_record::world::which("env").ok_or_else(|| anyhow!("no `env` on PATH"))?;
    let mut out = vec![
        env.display().to_string(),
        "-u".into(),
        "PYTHONPATH".into(),
        format!("PYTHONHASHSEED={hash_seed}"),
    ];
    out.extend(argv.iter().map(|a| if a == "-IB" { "-sPB".to_string() } else { a.clone() }));
    Ok(out)
}

fn stderr_file(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("openswarm-play-{}-{tag}.stderr", std::process::id()))
}

/// The label every container of this process carries, for [`reap`].
fn box_label() -> String {
    format!("openswarm.play={}", std::process::id())
}

/// Remove any container this process started that `--rm` has not (a killed game).
pub fn reap() {
    let Ok(out) = std::process::Command::new("docker")
        .args(["ps", "-aq", "--filter", &format!("label={}", box_label())])
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return;
    };
    let ids: Vec<String> =
        String::from_utf8_lossy(&out.stdout).split_whitespace().map(String::from).collect();
    crate::worldbox::remove(&ids);
}

fn spawn(game: &Game, hash_seed: u32, tag: &str) -> Result<ProgramWorld> {
    let argv = match &game.boxed {
        Some(b) => {
            let name = format!("openswarm-play-{}-{tag}-{hash_seed}", std::process::id());
            let mut a = b.argv(hash_seed, &name);
            if let Some(i) = a.iter().position(|x| x == "openswarm.play=1") {
                a[i] = box_label();
            }
            a
        }
        None => seeded_argv(&game.argv, hash_seed)?,
    };
    let path = stderr_file(tag);
    let _ = std::fs::remove_file(&path);
    let opts = ProgramOptions { stderr: Some(path), ..ProgramOptions::default() };
    ProgramWorld::spawn(&argv, opts)
        .map_err(|e| anyhow!("start the world program {:?}: {e}", game.argv))
}

/// Play one game under `hash_seed`.
pub fn play_once(game: &Game, hash_seed: u32, step_ms: i64, tag: &str) -> Result<Played> {
    let t0 = Instant::now();
    let world = spawn(game, hash_seed, tag)?;
    let rec = Recorder::new();
    let mut eng = Engine::new(&game.config, Box::new(world), rec.sinks()).map_err(|e| {
        // a world that dies before it answers (a syntax error, an import, setup raising) explains
        // itself on stderr: show it, not only the engine's "exited during hello"
        let tail = stderr_tail(tag);
        if tail.is_empty() {
            anyhow!("{e}")
        } else {
            anyhow!("{e}\n  the world's stderr:\n    {tail}")
        }
    })?;
    let agents: Vec<String> = eng.agents().to_vec();
    let team_of: std::collections::BTreeMap<String, Vec<usize>> = eng
        .teams()
        .iter()
        .map(|(team, members)| {
            (
                team.clone(),
                members.iter().filter_map(|m| agents.iter().position(|a| a == m)).collect(),
            )
        })
        .collect();
    let end = (game.seconds * 1000.0) as i64;
    eng.open(0);
    let (mut accepted, mut refused) = (0, 0);
    // per agent: when it looks next, and how long it last waited with nothing to play
    let mut next_look = vec![0i64; agents.len()];
    let mut idle = vec![0i64; agents.len()];
    let mut t = 0;
    while t <= end && eng.state() == State::Open {
        eng.advance(t);
        wake(&mut eng, &agents, &team_of, &mut next_look, &mut idle, t);
        for (i, a) in agents.iter().enumerate() {
            if eng.state() != State::Open || next_look[i] > t || eng.next_allowed(a, t, false) > t {
                continue;
            }
            let view = eng.view(a, t, None);
            let Some(m) = view.get("stubMove").filter(|m| m.is_object()) else {
                idle[i] = (idle[i] * 2).clamp(IDLE_FIRST_MS, IDLE_MAX_MS);
                next_look[i] = t + idle[i];
                continue;
            };
            idle[i] = 0;
            if eng.act(t, a, m)["ok"] == true {
                accepted += 1
            } else {
                refused += 1
            }
            wake(&mut eng, &agents, &team_of, &mut next_look, &mut idle, t);
        }
        t += step_ms.max(1);
    }
    eng.advance(end);
    if eng.state() == State::Open {
        eng.close(end, "time limit");
    }
    let standings = eng.standings();
    let final_state = eng.final_state();
    drop(eng);
    Ok(Played {
        accepted,
        refused,
        inputs: rec.inputs(),
        events: rec.events(),
        final_state,
        standings,
        ms: t0.elapsed().as_millis(),
    })
}

/// An idle agent looks again after this long, doubling up to [`IDLE_MAX_MS`] until woken.
const IDLE_FIRST_MS: i64 = 1_000;
const IDLE_MAX_MS: i64 = 8_000;

/// Agents the last events woke (by id, team or `*`) look again now.
fn wake(
    eng: &mut Engine,
    agents: &[String],
    team_of: &std::collections::BTreeMap<String, Vec<usize>>,
    next_look: &mut [i64],
    idle: &mut [i64],
    t: i64,
) {
    for (who, _) in eng.take_woken() {
        let hit: Vec<usize> = if who == "*" {
            (0..agents.len()).collect()
        } else if let Some(i) = agents.iter().position(|a| *a == who) {
            vec![i]
        } else {
            team_of.get(&who).cloned().unwrap_or_default()
        };
        for i in hit {
            next_look[i] = next_look[i].min(t);
            idle[i] = 0;
        }
    }
}

/// Replay `played`'s inputs through a fresh world (hash seed 0): `None` when every event and the
/// final state match.
fn replay(game: &Game, played: &Played) -> Result<(Option<openswarm_engine::Mismatch>, u128)> {
    let t0 = Instant::now();
    let world = spawn(game, HASH_SEEDS[0], "replay")?;
    let (events, final_state) =
        openswarm_engine::replay(&game.config, Box::new(world), &played.inputs)
            .map_err(|e| anyhow!("{e}"))?;
    Ok((
        compare(&played.events, &played.final_state, &events, &final_state),
        t0.elapsed().as_millis(),
    ))
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

fn stderr_tail(tag: &str) -> String {
    let text = std::fs::read_to_string(stderr_file(tag)).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(12)..].join("\n    ")
}

/// `openswarm play`: exit 0 when the world ran, is deterministic and replays; 1 otherwise.
pub fn run(o: &Opts) -> Result<i32> {
    let t0 = Instant::now();
    let game = match game(o)? {
        Ok(g) => g,
        Err(r) => {
            eprint!("{}", r.screen("play"));
            return Ok(1);
        }
    };
    /// Reaps this process's containers however `run` returns.
    struct Reap(bool);
    impl Drop for Reap {
        fn drop(&mut self) {
            if self.0 {
                reap();
            }
        }
    }
    let _reap = Reap(game.boxed.is_some());
    let step = o.step_ms.max(1);
    let (a, b) = std::thread::scope(|s| {
        let other = s.spawn(|| play_once(&game, HASH_SEEDS[1], step, "b"));
        let a = play_once(&game, HASH_SEEDS[0], step, "a");
        (a, other.join().unwrap_or_else(|_| Err(anyhow!("the second game panicked"))))
    });
    let (a, b) = (a?, b?);
    let (replayed, replay_ms) = replay(&game, &a)?;
    let f = &a.final_state;
    println!(
        "play: {}, {} scripted agents ({}), {} s simulated{}",
        game.label,
        game.agents,
        game.policy,
        game.seconds,
        if game.knobs.is_empty() {
            String::new()
        } else {
            format!(", params {}", game.knobs.join(" "))
        }
    );
    if let Some(b) = &game.boxed {
        println!(
            "sandbox: the world runs in a Docker container ({}; no network, read-only, unprivileged), not a world guest",
            b.image.split('@').next().unwrap_or(&b.image)
        );
    } else {
        let sdk = match game.via.as_str() {
            "dev" => "the checkout's SDK through uv",
            "carried" => "the SDK this openswarm carries, with this machine's python3",
            _ => "the installed SDK",
        };
        println!(
            "dev: the world runs in a host subprocess ({sdk}), not in a world guest: built-in, catalog or your own code only"
        );
    }
    println!("rank  agent        score");
    for s in a.standings.iter().take(10) {
        println!(
            "{:>4}  {:<11} {:>6}",
            s["rank"].as_i64().unwrap_or(0),
            s["id"].as_str().unwrap_or("?"),
            s["score"].to_string()
        );
    }
    if a.standings.len() > 10 {
        println!("      ... {} more", a.standings.len() - 10);
    }
    if let Some(ts) = f["teamScores"].as_object() {
        let scale = f["scale"].as_f64().unwrap_or(1.0).max(1.0);
        for (team, s) in ts.iter().take(10) {
            println!("team  {team:<11} {:>6}", s.as_f64().unwrap_or(0.0) / scale);
        }
    }
    let failed = f["worldFailed"].as_str().map(str::to_string);
    println!(
        "game: {} actions accepted, {} refused, {} events, closed: {}",
        a.accepted,
        a.refused,
        a.events.len(),
        f["closeReason"].as_str().unwrap_or("?")
    );
    let mut ok = true;
    if let Some(why) = &failed {
        ok = false;
        println!("WORLD FAILED: {}", clip(why, 400));
        let tail = stderr_tail("a");
        if !tail.is_empty() {
            println!("  the world's stderr:\n    {tail}");
        }
    }
    match compare(&a.events, &a.final_state, &b.events, &b.final_state) {
        None => println!(
            "determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same {} events and final state)",
            a.events.len()
        ),
        Some(m) => {
            ok = false;
            println!(
                "determinism: FAIL at {} {}: the game differs under PYTHONHASHSEED=0 and =1\n  seed 0: {}\n  seed 1: {}",
                m.what,
                m.index,
                clip(m.expected.as_deref().unwrap_or("(no event)"), 300),
                clip(m.got.as_deref().unwrap_or("(no event)"), 300)
            );
            println!("  why: the world depends on Python's hash order (iterating a set, or hash() of a str): the lab and the replay guest would disagree");
            println!("fix: iterate sorted(...) (or a list) wherever the order reaches an event, a score or a draw; then openswarm play again");
        }
    }
    match &replayed {
        None => println!("replay: PASS ({} inputs replayed through a fresh world give every event and the final state)", a.inputs.len()),
        Some(m) => {
            ok = false;
            println!(
                "replay: FAIL at {} {}\n  played:   {}\n  replayed: {}\nfix: the world must depend only on its inputs and game time (no clock, file, network or global state)",
                m.what,
                m.index,
                clip(m.expected.as_deref().unwrap_or("(no event)"), 300),
                clip(m.got.as_deref().unwrap_or("(no event)"), 300)
            );
        }
    }
    println!(
        "time: games {:.2} s and {:.2} s (in parallel), replay {:.2} s, total {:.2} s",
        a.ms as f64 / 1000.0,
        b.ms as f64 / 1000.0,
        replay_ms as f64 / 1000.0,
        t0.elapsed().as_secs_f64()
    );
    for tag in ["a", "b", "replay"] {
        let _ = std::fs::remove_file(stderr_file(tag));
    }
    if let Some(dir) = &o.record {
        let verdicts = json!({"ok": ok, "determinism": failed.is_none() &&
            compare(&a.events, &a.final_state, &b.events, &b.final_state).is_none(),
            "replay": replayed.is_none(), "worldFailed": failed});
        write_record(dir, &game, &a, step, &verdicts)?;
        println!("record: {}", dir.display());
    }
    Ok(if ok { 0 } else { 1 })
}

/// The play record (`play --record DIR`): what `compare` and `repeat` read. `DIR` must not exist.
/// `manifest.json` lists the sha256 of every other file, so a reader checks the bytes it uses.
pub fn write_record(
    dir: &Path,
    game: &Game,
    a: &Played,
    step_ms: i64,
    verdicts: &Value,
) -> Result<()> {
    use std::fmt::Write as _;
    std::fs::create_dir_all(dir.parent().unwrap_or(Path::new(".")))?;
    std::fs::create_dir(dir)
        .with_context(|| format!("{} must be a new directory", dir.display()))?;
    // the digest walk opens every component without following a link (macOS's /var is one)
    let dir = &dir.canonicalize()?;
    let put = |name: &str, bytes: &[u8]| -> Result<()> {
        std::fs::write(dir.join(name), bytes).with_context(|| format!("write {name}"))
    };
    if let Some(spec) = &game.spec {
        let text = crate::resolved::read_spec(spec)?;
        let _ = crate::cas::put(text.as_bytes());
        put("spec.toml", text.as_bytes())?;
        if let Some(l) = crate::project::lineage_of(spec) {
            put("lineage.json", &serde_json::to_vec_pretty(&l)?)?;
        }
    }
    put("config.json", &serde_json::to_vec(&game.config)?)?;
    let mut inputs = String::new();
    for i in &a.inputs {
        let _ = writeln!(inputs, "{}", serde_json::to_string(i)?);
    }
    put("inputs.jsonl", inputs.as_bytes())?;
    let mut events = String::new();
    for e in &a.events {
        let _ = writeln!(events, "{}", serde_json::to_string(e)?);
    }
    put("events.jsonl", events.as_bytes())?;
    put("final.json", &serde_json::to_vec(&a.final_state)?)?;
    put("world.json", &serde_json::to_vec_pretty(&game.world)?)?;
    let play = json!({"schema": "openswarm.play-record/1", "agents": game.agents,
        "seconds": game.seconds, "policy": game.policy, "stepMs": step_ms,
        "hashSeeds": HASH_SEEDS, "accepted": a.accepted, "refused": a.refused, "gameMs": a.ms as u64,
        "verdicts": verdicts, "openswarm": crate::VERSION,
        "model": "scripted: no model, a simulated clock (play)"});
    put("play.json", &serde_json::to_vec_pretty(&play)?)?;
    let files = openswarm_record::publish::run_files(dir, &["manifest.json"])?;
    let manifest = json!({"recordKind": "play", "outcome": {"ok": verdicts["ok"]},
        "world": game.world, "files": files});
    put("manifest.json", &serde_json::to_vec_pretty(&manifest)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teams_follow_agents_or_refuse() {
        assert_eq!(scale_teams(&Some(json!("1x50")), 50, 8).unwrap(), Some(json!("1x8")));
        assert_eq!(scale_teams(&Some(json!("5x10")), 50, 20).unwrap(), Some(json!("5x4")));
        assert!(scale_teams(&Some(json!("5x10")), 50, 8)
            .unwrap_err()
            .to_string()
            .contains("multiple of 5"));
        assert_eq!(scale_teams(&Some(json!("all")), 50, 8).unwrap(), Some(json!("all")));
        assert_eq!(scale_teams(&None, 50, 8).unwrap(), None);
    }

    #[test]
    fn the_seeded_command_reads_the_hash_seed() {
        let argv: Vec<String> = ["uv", "run", "python", "-IB", "-m", "openswarm.host", "market"]
            .map(String::from)
            .to_vec();
        let s = seeded_argv(&argv, 1).unwrap();
        assert!(
            s[0].ends_with("/env") && s[1..4] == ["-u", "PYTHONPATH", "PYTHONHASHSEED=1"],
            "{s:?}"
        );
        assert!(s.contains(&"-sPB".to_string()) && !s.contains(&"-IB".to_string()));
    }
}
