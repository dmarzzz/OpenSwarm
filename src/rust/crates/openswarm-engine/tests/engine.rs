//! The engine's pure logic, through its public API, with the native `EchoWorld` (and one tiny test
//! world).

use std::collections::BTreeMap;

use openswarm_engine::{
    compare, event_line, ranks, replay, ActOutcome, EchoWorld, Effect, Engine, Recorder, State,
    World, WorldInfo, WorldResult,
};
use openswarm_proto::{canonical, Event, Input};
use serde_json::{json, Map, Value};

fn engine(config: Value) -> (Engine, Recorder) {
    let rec = Recorder::new();
    let eng = Engine::new(&config, Box::new(EchoWorld::new()), rec.sinks()).expect("engine");
    (eng, rec)
}

fn ping(x: i64) -> Value {
    json!({"a": "ping", "x": x})
}

fn kinds(events: &[Event]) -> Vec<String> {
    events.iter().map(|e| e.kind.clone()).collect()
}

fn last(rec: &Recorder) -> Event {
    rec.events().last().cloned().expect("an event")
}

// --- config
// ------------------------------------------------------------------------------------------------------------

#[test]
fn config_short_forms_expand() {
    let (eng, _) = engine(json!({"task": "echo", "agents": 6, "teams": "3x2"}));
    assert_eq!(eng.agents(), ["agent-1", "agent-2", "agent-3", "agent-4", "agent-5", "agent-6"]);
    let teams: Vec<(&str, Vec<&str>)> = eng
        .teams()
        .iter()
        .map(|(t, m)| (t.as_str(), m.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        teams,
        [
            ("team-1", vec!["agent-1", "agent-2"]),
            ("team-2", vec!["agent-3", "agent-4"]),
            ("team-3", vec!["agent-5", "agent-6"])
        ]
    );
    assert_eq!(eng.params(), json!({"tickMs": 0, "frames": false}).as_object().unwrap());
    let err = Engine::new(
        &json!({"agents": 5, "teams": "2x2"}),
        Box::new(EchoWorld::new()),
        Recorder::new().sinks(),
    )
    .err()
    .unwrap();
    assert_eq!(err.to_string(), "bad config: teams 2x2 do not cover 5 agents");
    let err = Engine::new(
        &json!({"agents": 2, "channels": {"topology": "mesh"}}),
        Box::new(EchoWorld::new()),
        Recorder::new().sinks(),
    )
    .err()
    .unwrap();
    assert_eq!(err.to_string(), "bad config: unknown topology 'mesh'");
}

// --- refusals
// ----------------------------------------------------------------------------------------------------------

#[test]
fn budget_and_rate_refusals_and_the_free_refusal() {
    let (mut eng, rec) = engine(
        json!({"task": "echo", "agents": 2, "budget": {"actions": 3, "perSecond": 1, "burst": 1}}),
    );
    assert_eq!(
        eng.act(500, "agent-1", &ping(1))["error"],
        json!("the game has not opened yet; wait on \"open\"")
    );
    eng.open(1000);
    let r = eng.act(1000, "agent-1", &ping(1));
    assert_eq!(r, json!({"ok": true, "actionsLeft": 2, "count": 1, "cursor": r["cursor"]}));
    // same instant: the bucket (burst 1) is empty
    let r = eng.act(1000, "agent-1", &ping(2));
    assert_eq!(r["error"], json!("too fast: at most 1 actions per second (burst 1)"));
    let e = last(&rec);
    assert_eq!(
        event_line(&e),
        format!(
            r#"{{"actor":"agent-1","data":{{"refusedSoFar":2,"type":"ping","why":"too fast: at most 1 actions per second (burst 1)"}},"kind":"task.refused","n":{},"reason":"too fast: at most 1 actions per second (burst 1)","seq":4,"t":0}}"#,
            e.n
        )
    );
    assert_eq!(eng.next_allowed("agent-1", 1000, false), 2001);
    assert_eq!(eng.next_allowed("agent-1", 2000, false), 2000);
    // a refusal by the world costs no action
    let r = eng.act(2000, "agent-1", &json!({"a": "ping"}));
    assert_eq!(r["error"], json!("ping needs \"x\": a whole number"));
    assert_eq!(eng.view("agent-1", 2000, None)["actionsLeft"], json!(2));
    assert_eq!(eng.act(3000, "agent-1", &ping(3))["actionsLeft"], json!(1));
    assert_eq!(eng.act(4000, "agent-1", &ping(4))["actionsLeft"], json!(0));
    assert_eq!(
        eng.act(5000, "agent-1", &ping(5))["error"],
        json!("your action budget (3) is spent")
    );
    // body shape, unknown action, unknown agent
    let nine: Map<String, Value> = (0..9).map(|i| (i.to_string(), json!(i))).collect();
    assert_eq!(
        eng.act(5000, "agent-2", &Value::Object(nine))["error"],
        json!("the body must be a JSON object with \"a\": the action name")
    );
    assert_eq!(rec.inputs().last().unwrap().body, Some(json!({"a": null})));
    assert_eq!(
        eng.act(5000, "agent-2", &json!({"a": "order"}))["error"],
        json!("unknown action 'order'; actions: ping")
    );
    assert_eq!(
        eng.act(5000, "agent-2", &json!({"a": "it's"}))["error"],
        json!("unknown action \"it's\"; actions: ping")
    );
    assert_eq!(
        eng.act(5000, "agent-2", &json!({"a": "say", "text": "x"}))["error"],
        json!("there are no channels in this game")
    );
    assert_eq!(eng.act(5000, "mallory", &ping(1))["error"], json!("unknown agent"));
    let e = last(&rec);
    assert_eq!((e.actor.as_str(), e.data["refusedSoFar"].clone()), ("arena", json!(0)));
    let fin = eng.final_state();
    assert_eq!(fin["actionsUsed"], json!({"agent-1": 3, "agent-2": 0}));
    assert_eq!(fin["actionsRefused"], json!({"agent-1": 4, "agent-2": 4}));
}

// --- say ---------------------------------------------------------------------------------------------------------------

fn say(to: &str, text: &str) -> Value {
    json!({"a": "say", "to": to, "text": text})
}

#[test]
fn say_follows_every_topology() {
    // (topology, sender, to, ok?)
    let cases: &[(&str, &str, &str, Result<&str, &str>)] = &[
        ("none", "agent-1", "agent-2", Err("there are no channels in this game")),
        ("team", "agent-1", "team", Ok("team:team-1")),
        ("team", "agent-1", "agent-3", Ok("dm")),
        ("team", "agent-1", "agent-4", Err("you may not write to agent-4 in this game")),
        ("ring", "agent-1", "agent-2", Ok("dm")),
        ("ring", "agent-1", "team", Err("you have no team channel in this game")),
        ("hub", "agent-2", "agent-3", Err("you may not write to agent-3 in this game")),
        ("hub", "agent-2", "agent-1", Ok("dm")),
        ("hub", "agent-1", "agent-3", Ok("dm")),
        ("liaison", "agent-1", "agent-4", Ok("dm")),
        ("liaison", "agent-2", "agent-4", Err("you may not write to agent-4 in this game")),
        ("all", "agent-2", "agent-6", Ok("dm")),
        ("all", "agent-2", "public", Err("there is no public channel in this game")),
        ("all", "agent-2", "agent-2", Err("unknown recipient")),
    ];
    for (topology, from, to, want) in cases {
        let (mut eng, rec) = engine(
            json!({"task": "echo", "agents": 6, "teams": "2x3", "channels": {"topology": topology}}),
        );
        eng.open(0);
        let r = eng.act(10, from, &say(to, "hello there"));
        let e = last(&rec);
        match want {
            Ok(channel) => {
                assert_eq!(r["ok"], json!(true), "{topology} {from}->{to}: {r}");
                assert_eq!(e.data["channel"], json!(channel));
                assert_eq!(e.data["text"], json!("hello there"));
            }
            Err(why) => assert_eq!(r["error"], json!(why), "{topology} {from}->{to}"),
        }
    }
}

#[test]
fn say_sanitises_budgets_rates_and_evicts_loudly() {
    let (mut eng, rec) = engine(json!({"task": "echo", "agents": 3, "teams": "all",
        "channels": {"topology": "team", "public": true, "messageBudget": 5, "maxChars": 12, "inbox": 2}}));
    eng.open(0);
    let r = eng.act(0, "agent-1", &say("team", "hi <b>\n\"there\" friend"));
    assert_eq!(r, json!({"ok": true, "delivered": 2, "messagesLeft": 4, "cursor": eng.cursor()}));
    assert_eq!(last(&rec).data["text"], json!("hi b there f"));
    assert_eq!(
        eng.act(0, "agent-1", &say("team", "<>"))["error"],
        json!("a message needs \"text\" with some plain characters")
    );
    eng.act(0, "agent-1", &say("public", "two"));
    eng.act(0, "agent-1", &say("public", "three"));
    // the third message overflows both recipients' inboxes (cap 2)
    let evs = rec.events();
    let ev = evs.last().unwrap();
    assert_eq!(
        canonical(&ev.data),
        r#"{"agents":2,"messagesEvicted":2,"move":"2 inboxes full (cap 2): oldest message dropped","msg":3,"type":"evicted"}"#
    );
    assert_eq!(ev.actor, "arena");
    let r = eng.act(0, "agent-1", &say("public", "four"));
    assert_eq!(r["error"], json!("too fast: at most one message every 2 seconds (burst 3)"));
    assert_eq!(eng.next_allowed("agent-1", 0, true), 2001);
    let page = eng.messages("agent-2", 0, 50, None, None);
    assert_eq!(page["messages"].as_array().unwrap().len(), 2);
    assert_eq!(page["evicted"], json!(1));
    assert_eq!(page["received"], json!(3));
    let v = eng.view("agent-2", 0, Some(0));
    assert_eq!(v["unread"], json!(2));
    assert_eq!(
        v["messagesNote"],
        json!("messages shows the newest 10 only; arena messages prints every unread one (1 dropped by the inbox cap)")
    );
    assert_eq!(v["writeTo"], json!(["public", "team", "agent-1", "agent-3"]));
    for t in [2000, 4000] {
        assert_eq!(eng.act(t, "agent-1", &say("public", "more"))["ok"], json!(true));
    }
    assert_eq!(
        eng.act(6000, "agent-1", &say("public", "spent"))["error"],
        json!("your message budget (5) is spent")
    );
}

#[test]
fn messages_page_and_filter() {
    let (mut eng, _) = engine(json!({"task": "echo", "agents": 3, "teams": "all",
        "channels": {"topology": "all", "public": true, "messageBudget": 50}}));
    eng.open(0);
    let mut t = 0;
    for (from, to) in
        [("agent-1", "agent-2"), ("agent-3", "team"), ("agent-1", "public"), ("agent-3", "agent-2")]
    {
        assert_eq!(eng.act(t, from, &say(to, "m"))["ok"], json!(true));
        t += 2000;
    }
    let p = eng.messages("agent-2", 0, 2, None, None);
    assert_eq!(
        (p["more"].clone(), p["next"].clone(), p["unread"].clone()),
        (json!(true), json!(2), json!(2))
    );
    let p = eng.messages("agent-2", 2, 2, None, None);
    assert_eq!(
        (p["more"].clone(), p["next"].clone(), p["unread"].clone()),
        (json!(false), json!(4), json!(0))
    );
    let p = eng.messages("agent-2", 0, 50, Some("agent-3"), None);
    let ns: Vec<i64> =
        p["messages"].as_array().unwrap().iter().map(|m| m["n"].as_i64().unwrap()).collect();
    assert_eq!(ns, [2, 4]);
    let p = eng.messages("agent-2", 0, 50, None, Some("team"));
    let ns: Vec<i64> =
        p["messages"].as_array().unwrap().iter().map(|m| m["n"].as_i64().unwrap()).collect();
    assert_eq!(ns, [2]);
    assert_eq!(p["next"], json!(4));
}

// --- timers, standings, close
// ------------------------------------------------------------------------------------------

#[test]
fn timers_fire_in_order_at_exact_times_and_standings_keep_their_cadence() {
    let (mut eng, rec) =
        engine(json!({"task": "echo", "agents": 4, "teams": "2x2", "durationS": 5,
        "standingsEveryS": 2, "params": {"tickMs": 1000}}));
    eng.open(10_000);
    assert_eq!(eng.next_timer(), Some(11_000));
    eng.advance(14_500);
    let fired: Vec<(i64, String)> = rec
        .events()
        .iter()
        .filter(|e| {
            e.kind == "task.post" && matches!(e.data["type"].as_str(), Some("tick" | "teams"))
        })
        .map(|e| (e.t, e.data["move"].as_str().unwrap().to_string()))
        .collect();
    // at 2000 and 4000 both a tick (scheduled earlier) and the standings are due: the
    // earlier-scheduled one fires first
    assert_eq!(
        fired,
        [
            (1000, "tick 1".to_string()),
            (2000, "team standings".to_string()),
            (2000, "tick 2".to_string()),
            (3000, "tick 3".to_string()),
            (4000, "team standings".to_string()),
            (4000, "tick 4".to_string()),
        ]
    );
    assert_eq!(eng.now(), 4500);
    assert_eq!(eng.state(), State::Open);
    eng.advance(15_000);
    assert_eq!(eng.state(), State::Closed);
    let close = last(&rec);
    assert_eq!(close.t, 5000);
    assert_eq!(close.data["move"], json!("the game is closed: time limit"));
    assert_eq!(close.data["gameSeconds"], json!(5.0));
    assert_eq!(close.data["teams"], json!({"team-1": 0.0, "team-2": 0.0}));
    assert_eq!(eng.close_reason(), Some("time limit"));
    // the time limit is a timer, not an input
    assert_eq!(rec.inputs().iter().map(|i| i.k.as_str()).collect::<Vec<_>>(), ["open"]);
    assert_eq!(eng.final_state()["gameSeconds"], json!(5.0));
}

#[test]
fn the_operator_closes_with_an_input() {
    let (mut eng, rec) = engine(json!({"task": "echo", "agents": 2, "durationS": 60}));
    eng.open(1000);
    eng.act(1100, "agent-2", &ping(1));
    assert!(eng.close(3500, "closed by the operator"));
    assert!(!eng.close(3600, "again"));
    let inputs = rec.inputs();
    let close: &Input = inputs.last().unwrap();
    assert_eq!(
        canonical(&serde_json::to_value(close).unwrap()),
        r#"{"k":"close","seq":3,"t":3500,"why":"closed by the operator"}"#
    );
    let e = last(&rec);
    assert_eq!(
        event_line(&e),
        format!(
            r#"{{"actor":"arena","data":{{"gameSeconds":2.5,"move":"the game is closed: closed by the operator","standings":[{{"id":"agent-2","rank":1,"score":1.0}},{{"id":"agent-1","rank":2,"score":0.0}}],"teams":null,"type":"close"}},"kind":"task.post","n":{},"seq":3,"t":2500}}"#,
            e.n
        )
    );
    assert_eq!(eng.act(4000, "agent-1", &ping(1))["error"], json!("the game is closed"));
    let fin = eng.final_state();
    assert_eq!(fin["closeReason"], json!("closed by the operator"));
    assert_eq!(fin["task_final"], json!({"pings": 1, "ticks": 0}));
    assert_eq!(fin["firstActionMs"], json!({"agent-2": 100}));
}

// --- waits -------------------------------------------------------------------------------------------------------------

#[test]
fn wait_ready_follows_wakes_messages_and_the_close() {
    let (mut eng, _) = engine(json!({"task": "echo", "agents": 4, "teams": "2x2",
        "channels": {"topology": "team"}}));
    assert!(eng.wait_ready("agent-1", 0, &["open"], None).is_empty());
    eng.open(0);
    assert_eq!(eng.wait_ready("agent-1", 0, &["open", "mine"], None), ["open"]);
    let c = eng.cursor();
    assert!(eng.wait_ready("agent-1", c, &["open", "mine", "board", "messages"], None).is_empty());
    eng.act(10, "agent-1", &ping(1));
    assert_eq!(eng.wait_ready("agent-1", c, &["mine", "board"], None), ["mine", "board"]);
    assert_eq!(eng.wait_ready("agent-2", c, &["mine", "board"], None), ["board"]);
    let c = eng.cursor();
    eng.act(20, "agent-2", &say("agent-1", "psst"));
    assert_eq!(eng.wait_ready("agent-1", c, &["messages"], None), ["messages"]);
    // with a message cursor, messages stays ready while anything after it is unread, whatever the
    // event cursor
    let c = eng.cursor();
    assert!(eng.wait_ready("agent-1", c, &["messages"], None).is_empty());
    assert_eq!(eng.wait_ready("agent-1", c, &["messages"], Some(0)), ["messages"]);
    assert!(eng.wait_ready("agent-1", c, &["messages"], Some(1)).is_empty());
    let woken = eng.take_woken();
    assert!(woken.contains(&("agent-1".to_string(), "messages".to_string())));
    assert!(eng.take_woken().is_empty());
    eng.close(30, "done");
    assert_eq!(eng.wait_ready("agent-3", eng.cursor(), &["mine"], None), ["closed"]);
    assert_eq!(eng.wait_ready("agent-3", 0, &["closed"], None), ["closed"]);
}

// --- views -------------------------------------------------------------------------------------------------------------

/// A world whose view tries to overwrite the engine's keys.
struct Greedy;

impl World for Greedy {
    fn hello(&mut self, _config: &Map<String, Value>) -> WorldResult<WorldInfo> {
        let mut info = WorldInfo::new("greedy");
        info.scale = 4;
        info.actions.insert("grab".into(), "grab: 3 units".into());
        Ok(info)
    }
    fn act(
        &mut self,
        _: i64,
        _: &str,
        _: &str,
        _: &Map<String, Value>,
    ) -> WorldResult<(ActOutcome, Vec<Effect>)> {
        let out = json!({"ok": false, "actionsLeft": 999, "cursor": -1, "got": 3});
        Ok((ActOutcome::Accepted(out.as_object().unwrap().clone()), Vec::new()))
    }
    fn view(&mut self, _: i64, _: &str) -> WorldResult<Map<String, Value>> {
        Ok(json!({"you": "agent-9", "score": 999, "state": "won", "cursor": 0, "mine": true})
            .as_object()
            .unwrap()
            .clone())
    }
    fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>> {
        Ok([("agent-1".to_string(), 3), ("agent-2".to_string(), 0)].into())
    }
}

#[test]
fn a_world_never_overwrites_engine_keys() {
    let rec = Recorder::new();
    let mut eng =
        Engine::new(&json!({"agents": 2, "durationS": 10}), Box::new(Greedy), rec.sinks()).unwrap();
    assert_eq!(
        eng.view("agent-1", 0, None),
        *json!({"you": "agent-1", "task": "greedy", "state": "waiting", "cursor": 0})
            .as_object()
            .unwrap()
    );
    eng.open(0);
    let r = eng.act(0, "agent-1", &json!({"a": "grab"}));
    assert_eq!(r, json!({"ok": true, "actionsLeft": 29, "got": 3, "cursor": eng.cursor()}));
    let v = eng.view("agent-1", 2500, None);
    assert_eq!(v["you"], json!("agent-1"));
    assert_eq!(v["state"], json!("open"));
    assert_eq!(v["score"], json!(0.75));
    assert_eq!(v["rank"], json!(1));
    assert_eq!(v["secondsLeft"], json!(7.5));
    assert_eq!(v["cursor"], json!(eng.cursor()));
    assert_eq!(v["mine"], json!(true));
}

// --- ranks -------------------------------------------------------------------------------------------------------------

#[test]
fn ranks_share_on_ties() {
    let s: Vec<(String, i64)> = [("a", 3), ("b", 5), ("c", 3), ("d", 1), ("e", 5)]
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();
    let r = ranks(&s);
    assert_eq!(
        r,
        [("a", 3), ("b", 1), ("c", 3), ("d", 5), ("e", 1)]
            .iter()
            .map(|(k, v)| (k.to_string(), *v))
            .collect()
    );
    let (mut eng, _) = engine(json!({"task": "echo", "agents": 3}));
    eng.open(0);
    eng.act(0, "agent-2", &ping(1));
    eng.act(0, "agent-3", &ping(1));
    let st = eng.standings();
    assert_eq!(
        Value::Array(st),
        json!([{"id": "agent-2", "score": 1.0, "rank": 1}, {"id": "agent-3", "score": 1.0, "rank": 1},
               {"id": "agent-1", "score": 0.0, "rank": 3}])
    );
}

// --- frames
// ------------------------------------------------------------------------------------------------------------

#[test]
fn frames_are_throttled_by_game_time() {
    let (mut eng, rec) =
        engine(json!({"task": "echo", "agents": 2, "durationS": 10, "standingsEveryS": 0,
        "budget": {"actions": 10, "perSecond": 100, "burst": 10}, "params": {"frames": true}}));
    eng.open(0);
    for t in [0, 10, 20, 30] {
        eng.act(t, "agent-1", &ping(t));
    }
    eng.advance(260);
    let frames: Vec<(i64, Value)> = rec
        .events()
        .iter()
        .filter(|e| e.kind == "task.frame")
        .map(|e| (e.t, e.data["rows"][0][1].clone()))
        .collect();
    // the first now; the next three replace each other and the newest goes at the next slot (250)
    assert_eq!(frames, [(0, json!(1)), (250, json!(4))]);
}

// --- determinism and replay
// --------------------------------------------------------------------------------------------

fn scripted_game() -> (Value, Vec<Event>, Vec<Input>, Value) {
    let config = json!({"task": "echo", "seed": 7, "agents": 6, "teams": "2x3", "durationS": 20, "standingsEveryS": 3,
        "params": {"tickMs": 700, "frames": true}, "budget": {"actions": 12, "perSecond": 1.5, "burst": 2},
        "channels": {"topology": "liaison", "public": true, "inbox": 4, "messageBudget": 6}});
    let (mut eng, rec) = engine(config.clone());
    eng.open(5000);
    // a fixed pseudo-random schedule (an LCG) of pings, says and junk
    let mut s: u64 = 12345;
    let mut t = 5000;
    for _ in 0..400 {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        t += (s >> 33) as i64 % 120;
        let agent = format!("agent-{}", (s >> 20) % 7 + 1);
        let body = match (s >> 40) % 5 {
            0 | 1 => ping((s >> 10) as i64 % 100),
            2 => say(
                ["team", "public", "agent-1", "agent-4"][((s >> 12) % 4) as usize],
                "hello world",
            ),
            3 => json!({"a": "ping", "x": "not a number"}),
            _ => json!({"a": "dance"}),
        };
        eng.act(t, &agent, &body);
        let _ = eng.view(&agent, t, Some(0));
    }
    eng.advance(5000 + 20_000);
    let fin = eng.final_state();
    (config, rec.events(), rec.inputs(), fin)
}

#[test]
fn the_same_inputs_give_byte_identical_events() {
    let (config, events, inputs, fin) = scripted_game();
    let (_, events2, inputs2, fin2) = scripted_game();
    let a: Vec<String> = events.iter().map(event_line).collect();
    let b: Vec<String> = events2.iter().map(event_line).collect();
    assert_eq!(a, b);
    assert_eq!(inputs, inputs2);
    assert_eq!(canonical(&fin), canonical(&fin2));
    assert!(events.len() > 400, "{} events", events.len());
    // a replay of the input log reproduces the stream and the final state
    let (replayed, rfin) = replay(&config, Box::new(EchoWorld::new()), &inputs).unwrap();
    assert_eq!(compare(&events, &fin, &replayed, &rfin), None);
    // and a tampered record is caught at the first difference
    let mut bad = events.clone();
    bad[17].t += 1;
    let m = compare(&bad, &fin, &replayed, &rfin).unwrap();
    assert_eq!((m.index, m.what), (17, "event"));
    assert_eq!(m.got, Some(event_line(&events[17])));
    let m = compare(&events, &json!({}), &replayed, &rfin).unwrap();
    assert_eq!((m.index, m.what), (events.len(), "final"));
    assert!(kinds(&events).iter().any(|k| k == "task.frame"));
}

// --- parity with the lab's Python engine
// -------------------------------------------------------------------------------

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/echo-parity/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn echo_parity_with_the_lab_engine() {
    let config: Value = serde_json::from_str(&fixture("config.json")).unwrap();
    let inputs: Vec<Input> =
        fixture("inputs.jsonl").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let events: Vec<Event> =
        fixture("events.jsonl").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let fin: Value = serde_json::from_str(&fixture("final.json")).unwrap();
    // every recorded line is already canonical: our writer must reproduce Python's bytes
    for (line, e) in fixture("events.jsonl").lines().zip(&events) {
        assert_eq!(event_line(e), line);
    }
    let (got, gfin) = replay(&config, Box::new(EchoWorld::new()), &inputs).unwrap();
    assert_eq!(compare(&events, &fin, &got, &gfin), None);

    // the reads at the end, too
    let rec = Recorder::new();
    let mut eng = Engine::new(&config, Box::new(EchoWorld::new()), rec.sinks()).unwrap();
    for i in &inputs {
        match i.k.as_str() {
            "open" => {
                eng.open(i.t);
            }
            "act" => {
                eng.act(i.t, i.agent.as_deref().unwrap(), i.body.as_ref().unwrap());
            }
            _ => {}
        }
    }
    let reads: Value = serde_json::from_str(&fixture("reads.json")).unwrap();
    let end = eng.opened().unwrap() + eng.duration_ms() + 20;
    for a in ["agent-4", "agent-6"] {
        assert_eq!(
            canonical(&Value::Object(eng.view(a, end, Some(1)))),
            canonical(&reads["views"][a]),
            "view of {a}"
        );
    }
    assert_eq!(
        canonical(&eng.messages("agent-6", 0, 2, None, Some("team"))),
        canonical(&reads["messages"])
    );
}

// --- hostile scores
// ----------------------------------------------------------------------------------------------------

/// A world whose scores each fit an `i64` but whose team total does not.
struct Huge;

impl World for Huge {
    fn hello(&mut self, _config: &Map<String, Value>) -> WorldResult<WorldInfo> {
        Ok(WorldInfo::new("huge"))
    }
    fn act(
        &mut self,
        _: i64,
        _: &str,
        _: &str,
        _: &Map<String, Value>,
    ) -> WorldResult<(ActOutcome, Vec<Effect>)> {
        Ok((ActOutcome::Accepted(Map::new()), Vec::new()))
    }
    fn view(&mut self, _: i64, _: &str) -> WorldResult<Map<String, Value>> {
        Ok(Map::new())
    }
    fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>> {
        Ok([("agent-1".to_string(), i64::MAX - 1), ("agent-2".to_string(), 2)].into())
    }
}

#[test]
fn a_team_total_that_overflows_fails_the_world_without_a_panic() {
    let rec = Recorder::new();
    let config = json!({"agents": 2, "durationS": 10, "teams": "all"});
    let mut eng = Engine::new(&config, Box::new(Huge), rec.sinks()).unwrap();
    eng.open(0);
    let why = "the scores of team team-1 overflow a whole number";
    assert_eq!(eng.state(), State::Closed);
    assert_eq!(eng.failed(), Some(why));
    let reason = format!("world failed: {why}");
    assert_eq!(eng.close_reason(), Some(reason.as_str()));
    let close = rec.inputs().last().cloned().unwrap();
    assert_eq!((close.k.as_str(), close.why.as_deref()), ("close", Some(reason.as_str())));
    let fin = eng.final_state();
    assert_eq!(fin["teamScores"], json!({"team-1": 0}));
    assert_eq!(eng.view("agent-1", 100, None)["worldFailed"], json!(why));
    assert_eq!(eng.standings().len(), 2);
}
