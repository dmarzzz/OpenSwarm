//! What a world is to the engine: pure game logic behind the [`World`] trait.
//!
//! A world changes its own state and returns what it wants of the engine as data ([`Effect`]s); the
//! engine applies them in order after the call returns. A native Rust world and a world hosted
//! through `openswarm-world-transport` therefore expose the same interface. Every call carries game
//! time in milliseconds; the engine provides no wall clock, and external adapters own their
//! transport deadlines and I/O.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

/// Why a world call failed. Any failure fails the world: the engine closes the game with `world
/// failed: <why>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldError(pub String);

impl std::fmt::Display for WorldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WorldError {}

/// A world call's result.
pub type WorldResult<T> = Result<T, WorldError>;

/// `(target, topic)`: wake the waits of one agent, of everyone (`*`) or of a team, on a topic of
/// [`openswarm_proto::TOPICS`].
pub type Wake = (String, String);

/// Something a world asks of the engine, applied in order after the call that returned it.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// One event of a kind starting `task.`.
    Emit {
        /// `arena` or an agent id.
        actor: String,
        /// The event kind.
        kind: String,
        /// The event data (an object).
        data: Value,
        /// Waits to wake.
        wake: Vec<Wake>,
    },
    /// A `task.post` event: `{type, move: summary, ...data}`.
    Post {
        /// `arena` or an agent id.
        actor: String,
        /// `data.type`.
        type_: String,
        /// `data.move`, one line.
        summary: String,
        /// More fields of the event data.
        data: Map<String, Value>,
        /// Waits to wake.
        wake: Vec<Wake>,
    },
    /// A timer at a game time; [`World::on_timer`] is called at exactly that time.
    At {
        /// Game ms.
        t: i64,
        /// The timer's kind (never starting with `_`, which the engine keeps for itself).
        kind: String,
        /// Handed back to `on_timer`.
        payload: Value,
    },
    /// `score` events for the named agents, or for every agent whose score or rank changed
    /// (`None`).
    ScoreEvents {
        /// The agents, or everyone that changed.
        who: Option<Vec<String>>,
    },
    /// A frame for the page (checked and throttled by the engine, see [`crate::frames`]).
    Frame {
        /// `arena` or an agent id.
        actor: String,
        /// The frame.
        frame: Value,
    },
}

/// What a world answers to an action.
#[derive(Debug, Clone, PartialEq)]
pub enum ActOutcome {
    /// Accepted; the fields are added to the agent's reply.
    Accepted(Map<String, Value>),
    /// Refused, with the reason the agent reads. A refused action costs the agent nothing.
    Refused(String),
}

/// A world's answer when the engine asks for its state ([`World::state`]) or for the change its
/// last accepted action made ([`World::take_diff`]). The world defines the JSON; the world server
/// keeps it as the run's world state (`world/state.jsonl`, `src/docs/reference/run-record.md`).
#[derive(Debug, Clone, PartialEq)]
pub enum StateAnswer {
    /// The world keeps no state of this kind (no `state()`, or no `diff()`).
    None,
    /// A snapshot (the whole state) or a diff (an RFC 7396 merge patch from the state before the
    /// action to the state after it): a JSON object.
    Value(Value),
    /// The world has one but it was not taken: why (`too-large`, `world error: ...`), and its
    /// size in bytes of compact JSON when known.
    Skipped {
        /// Why it was not taken.
        why: String,
        /// Its size, when the world said it.
        bytes: Option<u64>,
    },
}

/// A world's metadata, from [`World::hello`].
#[derive(Debug, Clone, PartialEq)]
pub struct WorldInfo {
    /// The world's name.
    pub name: String,
    /// What one score unit is called.
    pub unit: String,
    /// Stored score units per displayed unit (scores are whole numbers; display = score / scale).
    pub scale: i64,
    /// Parameters and their defaults; the config's `params` override them.
    pub defaults: Map<String, Value>,
    /// The default per-agent budget (`actions`, `perSecond`, `burst`); the config's `budget`
    /// overrides it.
    pub budget: Map<String, Value>,
    /// The world's default channels (`topology`, `public`, ...); the config's `channels` keys are
    /// laid over them.
    pub channels: Map<String, Value>,
    /// The rules, one paragraph.
    pub rules: String,
    /// `{action: one-line description}`.
    pub actions: BTreeMap<String, String>,
}

impl WorldInfo {
    /// Metadata with the lab's defaults: unit `points`, scale 1, budget 30 actions at 0.5/s burst
    /// 3.
    pub fn new(name: &str) -> Self {
        WorldInfo {
            name: name.to_string(),
            unit: "points".into(),
            scale: 1,
            defaults: Map::new(),
            budget: default_budget(),
            channels: Map::new(),
            rules: String::new(),
            actions: BTreeMap::new(),
        }
    }
}

/// The lab's default per-agent budget: `{"actions": 30, "perSecond": 0.5, "burst": 3}`.
pub fn default_budget() -> Map<String, Value> {
    match json!({"actions": 30, "perSecond": 0.5, "burst": 3}) {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// A world: the game logic the engine drives. Methods mirror the lab's `Task`.
///
/// Every method may fail; a failure fails the world (the engine stops calling it and closes the
/// game).
pub trait World: Send {
    /// The first call: the expanded config (`task, seed, agents, teams, params, durationS,
    /// channels, ...`). Answers the world's metadata.
    fn hello(&mut self, config: &Map<String, Value>) -> WorldResult<WorldInfo>;

    /// Build the initial state. Called once, before the game opens, at game time 0.
    fn setup(&mut self) -> WorldResult<Vec<Effect>> {
        Ok(Vec::new())
    }

    /// The game has opened at game time `t` (always 0).
    fn on_open(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        let _ = t;
        Ok(Vec::new())
    }

    /// One action already inside the agent's budget and rate. `action` is one of
    /// [`WorldInfo::actions`].
    fn act(
        &mut self,
        t: i64,
        agent: &str,
        action: &str,
        body: &Map<String, Value>,
    ) -> WorldResult<(ActOutcome, Vec<Effect>)>;

    /// A timer scheduled with [`Effect::At`] is due at `t`.
    fn on_timer(&mut self, t: i64, kind: &str, payload: &Value) -> WorldResult<Vec<Effect>> {
        let _ = (t, kind, payload);
        Ok(Vec::new())
    }

    /// What this agent may see at `t`: a small object. Reads change nothing.
    fn view(&mut self, t: i64, agent: &str) -> WorldResult<Map<String, Value>>;

    /// `{agent: whole score units}` now. Agents missing count 0.
    fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>>;

    /// Bring time-dependent scores up to `t` (called before scores are read at a standing and at
    /// the close).
    fn settle(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        let _ = t;
        Ok(Vec::new())
    }

    /// The game is closing at `t`: last settlement.
    fn close(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        let _ = t;
        Ok(Vec::new())
    }

    /// The world's own figures for the record, from state only.
    fn final_state(&mut self) -> WorldResult<Value> {
        Ok(json!({}))
    }

    /// The world's state now, for the record: a JSON object of at most `max_bytes` bytes of compact
    /// JSON, or [`StateAnswer::Skipped`] when it is larger. Reads only: the world changes nothing.
    /// Default: the world keeps no state ([`StateAnswer::None`]).
    fn state(&mut self, max_bytes: usize) -> WorldResult<StateAnswer> {
        let _ = max_bytes;
        Ok(StateAnswer::None)
    }

    /// The change the last accepted [`World::act`] made, taken once: a merge patch
    /// ([`StateAnswer::Value`]), [`StateAnswer::Skipped`], or [`StateAnswer::None`] when the world
    /// provides no diffs. Default: none.
    fn take_diff(&mut self) -> StateAnswer {
        StateAnswer::None
    }

    /// The scripted move for `agent` (an action body), or `None`. Reads only; `policy` comes from
    /// the config.
    fn stub(
        &mut self,
        t: i64,
        agent: &str,
        view: &Map<String, Value>,
        policy: &str,
    ) -> WorldResult<Option<Value>> {
        let _ = (t, agent, view, policy);
        Ok(None)
    }
}
