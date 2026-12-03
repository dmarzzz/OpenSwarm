//! `ProgramWorld` against a tiny fake world program (Python, inline) that behaves, or misbehaves on
//! purpose. Every misbehaviour must fail the world with a clear reason, close the game, and never
//! panic.

use openswarm_engine::{compare, replay, Engine, Recorder, State};
use openswarm_world_transport::{ProgramOptions, ProgramWorld};
use serde_json::{json, Value};

const FAKE: &str = r#"
import sys, json, time
mode = sys.argv[1]
n = 0
closed, broken = False, False
def say(obj):
    sys.stdout.write(json.dumps(obj) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    req = json.loads(line)
    op, i = req['op'], req['id']
    fx, res = [], None
    if op == 'hello':
        res = {'name': 'fake', 'unit': 'points', 'scale': 2, 'defaults': {'k': 1}, 'budget': {'actions': 5},
               'rules': 'go when you like', 'actions': {'go': 'go: one point'}}
        if mode == 'badhello':
            res['actions'] = ['go']
        if mode == 'toomany':
            res['actions'] = {'a%d' % k: 'a%d' % k for k in range(25)}
        if mode == 'channels':
            res['channels'] = {'topology': 'all', 'public': True}
    elif op == 'act':
        a = req['agent']
        if mode == 'slow':
            time.sleep(5)
        if mode == 'notjson':
            print('hello there', flush=True)
            continue
        if mode == 'blank':
            print('   ', flush=True)
            continue
        if mode == 'die':
            sys.exit(3)
        if mode == 'raise':
            say({'id': i, 'ok': False, 'error': 'boom'})
            continue
        if mode == 'wrongid':
            i += 1
        n += 1
        res = {'accepted': True, 'out': {'n': n}}
        kind = 'evil' if mode == 'badkind' else 'task.went'
        actor = 'agent-99' if mode == 'badactor' else a
        fx = [{'emit': {'actor': actor, 'kind': kind, 'data': {'n': n}, 'wake': [[a, 'mine']]}},
              {'scoreEvents': {'who': None}}]
        if mode == 'big':
            res['out']['pad'] = 'x' * 300000
        if mode == 'badat':
            fx.append({'at': {'t': 10, 'kind': '_close', 'payload': None}})
        if mode == 'badwake':
            fx[0]['emit']['wake'] = [[a, 'everything']]
        if mode == 'bigrle':
            big = 2 ** 63 - 1
            fx.append({'frame': {'actor': 'arena', 'frame': {'variant': 'grid', 'id': 'g', 'w': 2, 'h': 1,
                                                             'palette': ['#000000'], 'rle': [big, 0, big, 0]}}})
        if mode == 'timerfail':
            fx.append({'at': {'t': 5000, 'kind': 'later', 'payload': {'n': n}}})
        if mode == 'ok':
            fx.append({'at': {'t': req['t'] + 100, 'kind': 'later', 'payload': {'n': n}}})
    elif op in ('settle', 'final') and mode == op + 'fail':
        say({'id': i, 'ok': False, 'error': op + ' broke'})
        continue
    elif op == 'close':
        closed = True
    elif op == 'view' and closed and mode == 'lateview':
        say({'id': i, 'ok': False, 'error': 'view broke'})
        continue
    elif op == 'scores' and broken:
        say({'id': i, 'ok': False, 'error': 'scores broke'})
        continue
    elif op == 'timer':
        if mode == 'timerfail':
            say({'id': i, 'ok': False, 'error': 'timer broke'})
            continue
        fx = [{'post': {'actor': 'arena', 'type': 'later', 'summary': 'later %d' % req['payload']['n'], 'data': {},
                        'wake': [['*', 'board']]}}]
    elif op == 'view':
        res = {'seen': req['agent'], 'you': 'nobody'}
        broken = closed and mode == 'latescores'
        if mode == 'bigview':
            res['pad'] = 'x' * 70000
        if mode == 'viewfx':
            fx = [{'scoreEvents': {'who': None}}]
    elif op == 'scores':
        res = {'agent-1': -2 ** 63 if mode == 'minscore' else n}
    elif op == 'final':
        res = {'done': True, 'n': n}
    elif op == 'stub':
        res = {'a': 'go'}
    say({'id': i, 'ok': True, 'result': res, 'effects': fx})
    if mode == 'spam' and op == 'hello':
        for _ in range(100000):
            say({'id': 0, 'ok': True})
"#;

fn program(mode: &str) -> Box<ProgramWorld> {
    let argv = ["python3", "-IB", "-c", FAKE, mode].map(String::from);
    Box::new(
        ProgramWorld::spawn(&argv, ProgramOptions { call_ms: 300, init_ms: 5_000, stderr: None })
            .expect("spawn"),
    )
}

fn config() -> Value {
    json!({"agents": 2, "durationS": 10, "standingsEveryS": 0, "stubMoves": true})
}

#[test]
fn a_well_behaved_program_plays_and_replays() {
    let rec = Recorder::new();
    let mut eng = Engine::new(&config(), program("ok"), rec.sinks()).expect("engine");
    assert_eq!(eng.info().name, "fake");
    assert_eq!(eng.rules(), "go when you like");
    assert_eq!(eng.budget()["actions"], json!(5));
    assert_eq!(eng.budget()["perSecond"], json!(0.5));
    eng.open(1000);
    let r = eng.act(1000, "agent-1", &json!({"a": "go"}));
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(r["n"], json!(1));
    let v = eng.view("agent-1", 1050, None);
    assert_eq!(v["seen"], json!("agent-1"));
    assert_eq!(v["you"], json!("agent-1"));
    assert_eq!(v["score"], json!(0.5));
    assert_eq!(v["stubMove"], json!({"a": "go"}));
    eng.advance(1200);
    assert!(eng.close(1300, "closed by the operator"));
    let events = rec.events();
    let posts: Vec<(&str, i64)> = events.iter().map(|e| (e.kind.as_str(), e.t)).collect();
    assert!(posts.contains(&("task.went", 0)), "{posts:?}");
    assert!(posts.contains(&("task.post", 100)), "{posts:?}");
    let fin = eng.final_state();
    assert_eq!(fin["task_final"], json!({"done": true, "n": 1}));
    assert_eq!(fin["scores"], json!({"agent-1": 1, "agent-2": 0}));
    // a fresh program fed the same inputs emits the same events
    let (got, gfin) = replay(&config(), program("ok"), &rec.inputs()).expect("replay");
    assert_eq!(compare(&events, &fin, &got, &gfin), None);
}

/// Open a game on a program in `mode`, act once, and return the reply and the engine.
fn misbehave(mode: &str) -> (Value, Engine, Recorder) {
    let rec = Recorder::new();
    let mut eng = Engine::new(&config(), program(mode), rec.sinks()).expect("engine");
    eng.open(1000);
    let r = eng.act(1100, "agent-1", &json!({"a": "go"}));
    (r, eng, rec)
}

fn assert_failed(mode: &str, why: &str) {
    let (r, mut eng, rec) = misbehave(mode);
    assert_eq!(r["ok"], json!(false), "{mode}: {r}");
    assert_eq!(r["error"], json!(format!("the world has failed: {why}")), "{mode}");
    assert_failed_after(&mut eng, &rec, mode, why);
}

fn assert_failed_after(eng: &mut Engine, rec: &Recorder, mode: &str, why: &str) {
    let last = rec.events().last().cloned().unwrap();
    let reason = format!("world failed: {why}");
    assert_eq!(last.data["move"], json!(format!("the game is closed: {reason}")), "{mode}");
    assert_failed_later(eng, rec, mode, why);
}

/// The checks of [`assert_failed_after`] but the close post's (a world that failed after the game
/// closed).
fn assert_failed_later(eng: &mut Engine, rec: &Recorder, mode: &str, why: &str) {
    assert_eq!(eng.state(), State::Closed, "{mode}");
    assert_eq!(eng.failed(), Some(why), "{mode}");
    let reason = format!("world failed: {why}");
    assert_eq!(eng.close_reason(), Some(reason.as_str()), "{mode}");
    let close = rec.inputs().last().cloned().unwrap();
    assert_eq!(
        (close.k.as_str(), close.why.as_deref()),
        ("close", Some(reason.as_str())),
        "{mode}"
    );
    // the dead world is never called again; reads still answer
    assert_eq!(eng.act(1200, "agent-1", &json!({"a": "go"}))["error"], json!("the game is closed"));
    let fin = eng.final_state();
    assert_eq!(fin["worldFailed"], json!(why), "{mode}");
    assert_eq!(fin["task_final"], json!({}), "{mode}");
}

#[test]
fn an_oversized_answer_fails_the_world() {
    assert_failed("big", "an answer to act is over 262144 bytes");
}

#[test]
fn a_slow_answer_fails_the_world() {
    assert_failed("slow", "act took longer than 300 ms");
}

#[test]
fn a_bad_effect_kind_fails_the_world() {
    assert_failed(
        "badkind",
        "an event kind is a plain name starting \"task.\" (not task.frame, task.frame.dropped, task.refused, task.failed): evil",
    );
}

#[test]
fn an_unknown_actor_fails_the_world() {
    assert_failed("badactor", "actor agent-99 is neither arena nor an agent of the game");
}

#[test]
fn a_line_that_is_not_json_fails_the_world() {
    assert_failed("notjson", "the answer to act is not a JSON object");
}

#[test]
fn a_blank_line_fails_the_world() {
    assert_failed("blank", "the answer to act is not a JSON object");
}

#[test]
fn a_program_that_dies_fails_the_world() {
    assert_failed("die", "the world program exited during act");
}

#[test]
fn a_raise_fails_the_world() {
    assert_failed("raise", "the world raised in act: boom");
}

#[test]
fn a_wrong_answer_id_fails_the_world() {
    assert_failed("wrongid", "the answer to act has the wrong id");
}

#[test]
fn a_reserved_timer_kind_fails_the_world() {
    assert_failed(
        "badat",
        "a timer is {t: game ms within the game, kind: a plain name not starting with _, payload of at most 4096 bytes}",
    );
}

#[test]
fn an_unknown_wake_topic_fails_the_world() {
    assert_failed("badwake", "wake is a list of at most 64 [agent, \"*\" or team, topic] pairs");
}

#[test]
fn an_oversized_view_fails_the_world_and_closes_the_game() {
    let rec = Recorder::new();
    let mut eng = Engine::new(&config(), program("bigview"), rec.sinks()).expect("engine");
    eng.open(1000);
    let v = eng.view("agent-1", 1100, None);
    assert_eq!(v["you"], json!("agent-1"));
    assert!(v.get("pad").is_none());
    // the view answered is the closed game's, not a stale open one
    assert_eq!(v["state"], json!("closed"));
    assert_eq!(v["worldFailed"], json!("view must answer an object of at most 65536 bytes"));
    assert_eq!(v["cursor"], json!(eng.cursor()));
    assert_failed_after(
        &mut eng,
        &rec,
        "bigview",
        "view must answer an object of at most 65536 bytes",
    );
}

#[test]
fn effects_from_a_read_fail_the_world() {
    let rec = Recorder::new();
    let mut eng = Engine::new(&config(), program("viewfx"), rec.sinks()).expect("engine");
    eng.open(1000);
    eng.view("agent-2", 1100, None);
    assert_failed_after(&mut eng, &rec, "viewfx", "view may not have effects");
}

#[test]
fn a_bad_hello_refuses_the_engine() {
    let err = Engine::new(&config(), program("badhello"), Recorder::new().sinks())
        .err()
        .expect("an error");
    assert_eq!(err.to_string(), "world failed: hello: actions is {name: description}");
}

#[test]
fn a_missing_program_is_an_io_error() {
    let argv = ["/nonexistent/world-program".to_string()];
    assert!(ProgramWorld::spawn(&argv, ProgramOptions::default()).is_err());
}

#[test]
fn more_than_24_actions_refuse_the_engine() {
    let err = Engine::new(&config(), program("toomany"), Recorder::new().sinks())
        .err()
        .expect("an error");
    assert_eq!(err.to_string(), "world failed: hello: at most 24 actions, not 25");
}

#[test]
fn a_hosted_worlds_default_channels_apply_under_the_configs() {
    let eng = Engine::new(&config(), program("channels"), Recorder::new().sinks()).expect("engine");
    assert!(eng.channels().on);
    assert_eq!((eng.channels().topology.as_str(), eng.channels().public), ("all", true));
    let mut c = config();
    c["channels"] = json!({"public": false, "messageBudget": 3});
    let eng = Engine::new(&c, program("channels"), Recorder::new().sinks()).expect("engine");
    assert_eq!(
        (eng.channels().topology.as_str(), eng.channels().public, eng.channels().budget),
        ("all", false, 3)
    );
    // a world without defaults keeps the lab's: no channels unless the config asks
    let eng = Engine::new(&config(), program("ok"), Recorder::new().sinks()).expect("engine");
    assert!(!eng.channels().on);
}

#[test]
fn the_smallest_i64_score_fails_the_world_without_a_panic() {
    let rec = Recorder::new();
    let mut eng = Engine::new(&config(), program("minscore"), rec.sinks()).expect("engine");
    eng.open(1000);
    assert_eq!(eng.state(), State::Closed);
    assert_failed_after(&mut eng, &rec, "minscore", "scores must answer {agent: whole number}");
}

#[test]
fn rle_counts_that_overflow_drop_the_frame_without_a_panic() {
    let (r, eng, rec) = misbehave("bigrle");
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(eng.state(), State::Open);
    let dropped: Vec<_> =
        rec.events().into_iter().filter(|e| e.kind == "task.frame.dropped").collect();
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert!(dropped[0].data.to_string().contains("rle covers"), "{:?}", dropped[0].data);
}

#[test]
fn a_failing_timer_closes_the_game_at_once_before_the_time_limit() {
    let (_, mut eng, rec) = misbehave("timerfail");
    // the world timer is due at game 5 s, the time limit at 10 s: both are due by this advance
    eng.advance(1000 + 20_000);
    let why = "the world raised in timer: timer broke";
    assert_failed_after(&mut eng, &rec, "timerfail", why);
    assert_eq!(rec.inputs().last().unwrap().t, 1000 + 5_000);
    assert_eq!(eng.final_state()["gameSeconds"], json!(5.0));
    let (got, gfin) = replay(&config(), program("timerfail"), &rec.inputs()).expect("replay");
    assert_eq!(compare(&rec.events(), &eng.final_state(), &got, &gfin), None);
}

#[test]
fn a_world_that_fails_to_settle_on_the_time_limit_closes_with_the_failure() {
    let (_, mut eng, rec) = misbehave("settlefail");
    eng.advance(1000 + 10_000);
    assert_failed_after(&mut eng, &rec, "settlefail", "the world raised in settle: settle broke");
    assert_eq!(rec.inputs().last().unwrap().t, 1000 + 10_000);
    let (got, gfin) = replay(&config(), program("settlefail"), &rec.inputs()).expect("replay");
    assert_eq!(compare(&rec.events(), &eng.final_state(), &got, &gfin), None);
}

#[test]
fn a_world_that_fails_to_settle_an_operators_close_closes_with_the_failure() {
    let (_, mut eng, rec) = misbehave("settlefail");
    assert!(eng.close(2000, "closed by the operator"));
    assert_eq!(eng.close_reason(), Some("world failed: the world raised in settle: settle broke"));
    // the operator's close is logged, then the failure's, at the same time
    let inputs = rec.inputs();
    let tail: Vec<(&str, Option<&str>, i64)> =
        inputs[inputs.len() - 2..].iter().map(|i| (i.k.as_str(), i.why.as_deref(), i.t)).collect();
    assert_eq!(
        tail,
        [
            ("close", Some("closed by the operator"), 2000),
            ("close", Some("world failed: the world raised in settle: settle broke"), 2000)
        ]
    );
    assert_failed_after(&mut eng, &rec, "settlefail", "the world raised in settle: settle broke");
    let (got, gfin) = replay(&config(), program("settlefail"), &rec.inputs()).expect("replay");
    assert_eq!(compare(&rec.events(), &eng.final_state(), &got, &gfin), None);
}

#[test]
fn a_world_that_fails_its_final_on_an_open_game_closes_it() {
    let (_, mut eng, rec) = misbehave("finalfail");
    assert_eq!(eng.state(), State::Open);
    let fin = eng.final_state();
    assert_eq!(fin["state"], json!("closed"));
    assert_eq!(fin["closeReason"], json!("world failed: the world raised in final: final broke"));
    assert_failed_after(&mut eng, &rec, "finalfail", "the world raised in final: final broke");
}

#[test]
fn a_program_that_writes_without_being_asked_fails_the_world() {
    let rec = Recorder::new();
    let eng = Engine::new(&config(), program("spam"), rec.sinks()).expect("engine");
    assert_eq!(eng.state(), State::Closed);
    assert_eq!(eng.close_reason(), Some("world failed: the answer to setup has the wrong id"));
}

/// Close a game on a program in `mode` normally, then check that a failing read made the failure
/// the reason, with a logged `close` input, and that a replay of the record matches.
fn assert_failed_after_close(mode: &str, why: &str, read: impl Fn(&mut Engine)) {
    let (r, mut eng, rec) = misbehave(mode);
    assert_eq!(r["ok"], json!(true), "{mode}: {r}");
    assert!(eng.close(2000, "closed by the operator"));
    assert_eq!(eng.close_reason(), Some("closed by the operator"));
    assert_eq!(eng.failed(), None);
    read(&mut eng);
    assert_failed_later(&mut eng, &rec, mode, why);
    let closes: Vec<(String, Option<String>)> =
        rec.inputs().into_iter().filter(|i| i.k == "close").map(|i| (i.k, i.why)).collect();
    assert_eq!(
        closes,
        [
            ("close".to_string(), Some("closed by the operator".to_string())),
            ("close".into(), Some(format!("world failed: {why}")))
        ]
    );
    let fin = eng.final_state();
    assert_eq!(fin["closeReason"], json!(format!("world failed: {why}")));
    let (got, gfin) = replay(&config(), program(mode), &rec.inputs()).expect("replay");
    assert_eq!(compare(&rec.events(), &fin, &got, &gfin), None, "{mode}");
}

#[test]
fn a_world_that_fails_its_final_after_the_close_makes_the_failure_the_reason() {
    assert_failed_after_close("finalfail", "the world raised in final: final broke", |eng| {
        let fin = eng.final_state();
        assert_eq!(
            fin["closeReason"],
            json!("world failed: the world raised in final: final broke")
        );
        assert_eq!(fin["inputs"], json!(4));
    });
}

#[test]
fn a_world_that_fails_a_view_after_the_close_makes_the_failure_the_reason() {
    assert_failed_after_close("lateview", "the world raised in view: view broke", |eng| {
        let v = eng.view("agent-1", 2500, None);
        assert_eq!(v["state"], json!("closed"));
        assert_eq!(v["worldFailed"], json!("the world raised in view: view broke"));
    });
}

#[test]
fn a_world_that_fails_its_scores_after_the_close_makes_the_failure_the_reason() {
    assert_failed_after_close("latescores", "the world raised in scores: scores broke", |eng| {
        assert_eq!(eng.view("agent-1", 2500, None)["seen"], json!("agent-1"));
        let s = eng.standings();
        assert_eq!(s[0], json!({"id": "agent-1", "score": 0.5, "rank": 1}));
    });
}
