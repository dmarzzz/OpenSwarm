//! openswarm-proto: the wire types every OpenSwarm process shares, host and guest alike
//! (`docs/SPEC.md` §3 and §4 is the reference; the two change together).
//!
//! Everything here is plain data with serde and a few pure functions over it. The host services,
//! the engine, the record, the sandbox providers and both guest binaries depend on this crate; it
//! depends on no other crate of the workspace, so a guest and the host agree on every byte by
//! construction.
//!
//! ```text
//!   guest root ──Fact──► provider ──► facts.jsonl      edge ──Access──► access.jsonl
//!   edge ──tag──► world server, gateway (verify)       gateway ──Spend──► spend.jsonl
//!   world server ──Input, Event──► inputs.jsonl, events.jsonl (canonical JSON)
//!   engine ◄──WorldRequest, WorldAnswer──► world program
//! ```
//!
//! - Records: [`Input`], [`Event`], [`Fact`] (with [`GuestClock`] and [`EpisodeState`]), [`Spend`]
//!   and [`Access`], one JSON line each. [`canonical`] writes the sorted, space-free form replay
//!   compares byte for byte; [`pyjson`] renders numbers and strings as the lab's Python does, so a
//!   lab recording and ours agree.
//! - The world protocol: [`WorldRequest`], [`WorldAnswer`], [`WORLD_API`], the wake [`TOPICS`] and
//!   the sizes and deadlines the engine holds a world program to ([`world_limits`]).
//! - Identity: the edge's header names ([`HDR_AGENT`], [`HDR_TAG`], [`HDR_REQUEST`]; everything
//!   under [`HDR_PREFIX`] is dropped from a guest's request) and [`tag`], the HMAC-SHA256 the edge
//!   signs ([`tag::sign`]) and the world server and the gateway verify in constant time
//!   ([`tag::verify`]) with the secret all three load through [`tag::read_secret`].
//! - The guest's fixed addresses, [`GUEST_EDGE_ADDR`], [`VSOCK_EDGE_PORT`], [`VSOCK_FACTS_PORT`]
//!   and [`GUEST_FACTS_SOCK`], and the facts protocol version [`FACTS_VERSION`].
//! - The swarm spec ([`spec::SwarmSpec`] and its tables) with its pure validation, typed world
//!   parameters ([`params`]) and guest memory accounting ([`guest_memory`]).
//! - [`strict`]: checks on the raw bytes of a frame before serde sees it (one top-level object, no
//!   duplicate key, bounded nesting, a per-kind field allowlist), because serde keeps the last
//!   duplicate and does not reject extra fields on a unit variant.
//! - [`probes`]: the confinement probe names an isolating guest must report, one list per guest
//!   kind, shared by the guest that runs them and the host that requires them.
//!
//! Trust. A `Fact` is believed because of the channel it arrives on (root's socket), never its
//! content; a tag is believed only after `verify`; a spec is operator input and is validated, not
//! trusted. Nothing here opens a socket, reads a clock or loads world code; `read_secret` is the
//! one file read, bounded at [`tag::MAX_SECRET_FILE_BYTES`] and refused under
//! [`tag::MIN_SECRET_BYTES`].

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub mod benchmark_decision;
pub mod benchmark_recipe;
pub mod guest_memory;
pub mod params;
pub mod probes;
pub mod pyjson;
pub mod spec;
mod spec_validation;
pub mod strict;
pub mod tag;

/// The world protocol version spoken on a world program's stdio (SPEC §4.3).
pub const WORLD_API: u32 = 1;

/// Header the edge adds to every request it forwards: the agent's short id.
pub const HDR_AGENT: &str = "x-openswarm-agent";
/// Header the edge adds: hex HMAC-SHA256 over `"{agent}\n{request_id}"` with the run's edge secret.
pub const HDR_TAG: &str = "x-openswarm-tag";
/// Header the edge adds: a per-request id, unique within the run, in the canonical spelling
/// [`request_id`] gives.
pub const HDR_REQUEST: &str = "x-openswarm-request";

/// An agent's short name: the part after its namespace (`local/agent-7` gives `agent-7`; a name
/// without a `/` is returned whole).
pub fn agent_short(agent: &str) -> &str {
    agent.rsplit('/').next().unwrap_or(agent)
}

/// An agent's namespace: the part before the last `/` (`local/agent-7` gives `Some("local")`),
/// `None` for a name without one.
pub fn agent_namespace(agent: &str) -> Option<&str> {
    agent.rsplit_once('/').map(|(ns, _)| ns)
}

/// The one spelling of a request id, everywhere a record names a request: `agent-N-K`, the
/// agent's short name and the edge's per-agent counter `K` (from 1, continued across an edge
/// restart). The namespace never enters it; a record that needs the namespace carries it as its
/// own field (`ns` on the gateway's lines).
pub fn request_id(agent: &str, n: u64) -> String {
    format!("{}-{n}", agent_short(agent))
}
/// Any request header from a guest that starts with this prefix is dropped by the edge before
/// routing.
pub const HDR_PREFIX: &str = "x-openswarm-";
/// The response header the edge adds to every reply it sends a guest, edge-made or relayed:
/// the authenticated request id ([`request_id`]) the request was handled under, the one spelling
/// every record uses. A copy arriving from a guest or an upstream is dropped first, so the value
/// is always the edge's own. A request that never got a reply has none; nothing invents one.
pub const HDR_RESPONSE_REQUEST: &str = "openswarm-request-id";

/// Where `swarm-init` serves the edge inside every guest, and the vsock ports used by
/// `firecracker`.
pub const GUEST_EDGE_ADDR: &str = "127.0.0.1:4000";
pub const VSOCK_EDGE_PORT: u32 = 4000;
pub const VSOCK_FACTS_PORT: u32 = 4001;
/// The world guest's relayed stdio transport (`docs/RUST_GUEST.md` world role; init dials the host
/// once).
pub const VSOCK_WORLD_PORT: u32 = 4002;
/// The one host→guest `RestoreBind` (`docs/RUST_GUEST.md` §10): a template-wait guest dials the
/// host once (`docs/RUST_SNAPSHOTS.md` §2.5).
pub const VSOCK_RESTORE_PORT: u32 = 4003;
/// Paths inside a guest.
pub const GUEST_EDGE_SOCK_APPLE: &str = "/var/host-services/ssh-auth.sock";
pub const GUEST_RUN_DIR: &str = "/run/openswarm";
pub const GUEST_FACTS_SOCK: &str = "/run/openswarm/facts.sock";

/// One input, logged before it is applied (`inputs.jsonl`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Input {
    pub seq: u64,
    /// Arena time in whole milliseconds (the world server's clock; replay feeds it back).
    pub t: i64,
    /// `open | act | close`
    pub k: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// On an `act`: the edge's authenticated request id ([`request_id`]) the action arrived
    /// under, so a request is followed from `access.jsonl` into the input, the events its `seq`
    /// caused and the Witness transcript's calls. Outside every digest a replay compares; the
    /// engine never reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<String>,
}

/// One event (`events.jsonl`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub n: u64,
    pub seq: u64,
    /// Game time in milliseconds.
    pub t: i64,
    pub actor: String,
    pub kind: String,
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Who a wake is for: one agent, everyone (`*`), or a team id.
pub type WakeTarget = String;
/// `(target, topic)`
pub type Wake = (WakeTarget, String);

/// Topics an agent may wait on.
pub const TOPICS: &[&str] =
    &["open", "closed", "messages", "mine", "board", "market", "sites", "occupancy", "team"];

// ---- world protocol (SPEC §4.3)
// -------------------------------------------------------------------------------------

/// Engine → world program.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorldRequest {
    pub id: u64,
    pub op: String,
    #[serde(flatten)]
    pub args: Map<String, Value>,
}

/// World program → engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorldAnswer {
    pub id: u64,
    pub ok: bool,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub effects: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Limits the engine enforces on a world program (SPEC §4.3).
pub mod world_limits {
    pub const CALL_MS: u64 = 5_000;
    pub const INIT_MS: u64 = 30_000;
    pub const MAX_ANSWER: usize = 256 * 1024;
    pub const MAX_VIEW: usize = 64 * 1024;
    pub const MAX_DATA: usize = 8 * 1024;
    pub const MAX_PAYLOAD: usize = 4 * 1024;
    pub const MAX_FINAL: usize = 64 * 1024;
}

// ---- facts (SPEC §4.2)
// ----------------------------------------------------------------------------------------------

/// The facts protocol this crate speaks (`docs/RUST_GUEST.md` §4): the first fact of every guest is
/// `{"k":"facts","v":FACTS_VERSION}`, and a host reader refuses any other version.
pub const FACTS_VERSION: u32 = 2;

/// How an episode ended, as root's `swarm-init` observed it (`docs/RUST_GUEST.md` §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EpisodeState {
    Running,
    Exited,
    Signaled,
    Deadline,
    Oom,
    Cancelled,
    /// The cleanup proof could not be established (an escaped process, or an unreadable `/proc` or
    /// cgroup file).
    ProofFailed,
}

/// A fact from root's `swarm-init` in a guest (`facts.jsonl`, with `agent` and host time added by
/// the orchestrator). Only `runner` carries anything a non-root process said, and it says so by its
/// kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "lowercase")]
pub enum Fact {
    /// First: the facts protocol version.
    Facts {
        v: u32,
    },
    /// The sha256 of the guest's launch manifest, for the host to compare with the recipe's
    /// `launches_digest`.
    Launches {
        digest: String,
    },
    /// Root's own observation of one episode: its end, its output volume and the cgroup's
    /// accounting, and the cleanup proof (`cgroup_empty && agent_procs == 0`) that must hold
    /// before the next episode starts.
    Episode {
        n: u32,
        launch: String,
        state: EpisodeState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        ms: u64,
        stdout_bytes: u64,
        stderr_bytes: u64,
        truncated: bool,
        peak_mem_bytes: u64,
        oom_kills: u64,
        pids_max_events: u64,
        cpu_usec: u64,
        escaped: u64,
        cgroup_empty: bool,
        agent_procs: u64,
    },
    /// Docker prototyping only: root observed the agent UID cohort empty after an episode.
    /// Resource limits apply to the entire container. This is not a native cgroup cleanup proof
    /// and deliberately carries no fabricated per-episode kernel accounting.
    #[serde(rename = "prototype-episode")]
    PrototypeEpisode {
        n: u32,
        launch: String,
        state: EpisodeState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        ms: u64,
        stdout_bytes: u64,
        stderr_bytes: u64,
        truncated: bool,
        agent_procs: u64,
    },
    /// The runner's own judgment of an episode (`closed`, `budget spent`, …), authenticated by its
    /// uid and relayed by root; never a cleanup proof.
    Runner {
        n: u32,
        why: String,
        moves: u64,
    },
    /// A world guest's root facts about what it is about to run: the bundle drive it verified, the
    /// interpreter row and the SDK it unpacked (`docs/RUST_WORLD_GUESTS.md`).
    World {
        bundle_sha256: String,
        python: String,
        sdk_sha256: String,
    },
    Ready,
    /// A template guest's self-seal on entering `template-wait` (`docs/RUST_SNAPSHOTS.md` §1).
    Sealed {
        cohort_empty: bool,
        no_workload_started: bool,
        vmgenid_bound: bool,
        vmfork_notifications: u64,
        facts_reset: bool,
    },
    /// A restored clone saw the VMGenID fork notification(s) beyond the sealed count.
    Restored {
        generation: u64,
    },
    /// A restored clone's fresh identity evidence after the reseed.
    Bound {
        boot_id: String,
        random_sample: String,
        realtime_s: i64,
    },
    Probe {
        name: String,
        ok: bool,
        #[serde(default)]
        detail: String,
    },
    Timing {
        phase: String,
        ms: u64,
    },
    Done {
        why: String,
    },
    Survivors {
        n: u64,
    },
    Log {
        line: String,
    },
}

/// The guest's own clocks on a fact line (SPEC §4.2, G1): `up`, its uptime in ms from
/// `/proc/uptime`, and `guestT`, its wall clock in unix ms, both read when the line was written.
/// Every kind may carry them ([`CLOCK_FIELDS`]); a guest that predates them sends neither, and its
/// facts still parse. They are for checking a guest's clock against the host's arrival stamp, never
/// for ordering. They live beside [`Fact`], not in its variants, so a fact's meaning and every
/// match on it are unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestClock {
    #[serde(default, deserialize_with = "present_ms", skip_serializing_if = "Option::is_none")]
    pub up: Option<u64>,
    #[serde(
        default,
        rename = "guestT",
        deserialize_with = "present_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub guest_t: Option<u64>,
}

/// A clock that is on the line is a whole number of ms: `null` is refused, never read as absent.
fn present_ms<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

/// The wire names of [`GuestClock`], allowed on every fact kind.
pub const CLOCK_FIELDS: [&str; 2] = ["up", "guestT"];

/// A kind's field list with [`CLOCK_FIELDS`] appended.
macro_rules! clocked {
    ($($f:literal),* $(,)?) => {
        &[$($f,)* "up", "guestT"]
    };
}

impl Fact {
    /// The fields each kind may carry (besides `k`), the guest clocks ([`CLOCK_FIELDS`]) included;
    /// `None` for an unknown kind.
    pub fn fields(kind: &str) -> Option<&'static [&'static str]> {
        Some(match kind {
            "facts" => clocked!["v"],
            "launches" => clocked!["digest"],
            "episode" => clocked![
                "n",
                "launch",
                "state",
                "exit_code",
                "signal",
                "ms",
                "stdout_bytes",
                "stderr_bytes",
                "truncated",
                "peak_mem_bytes",
                "oom_kills",
                "pids_max_events",
                "cpu_usec",
                "escaped",
                "cgroup_empty",
                "agent_procs",
            ],
            "prototype-episode" => clocked![
                "n",
                "launch",
                "state",
                "exit_code",
                "signal",
                "ms",
                "stdout_bytes",
                "stderr_bytes",
                "truncated",
                "agent_procs",
            ],
            "runner" => clocked!["n", "why", "moves"],
            "world" => clocked!["bundle_sha256", "python", "sdk_sha256"],
            "ready" => clocked![],
            "sealed" => clocked![
                "cohort_empty",
                "no_workload_started",
                "vmgenid_bound",
                "vmfork_notifications",
                "facts_reset",
            ],
            "restored" => clocked!["generation"],
            "bound" => clocked!["boot_id", "random_sample", "realtime_s"],
            "probe" => clocked!["name", "ok", "detail"],
            "timing" => clocked!["phase", "ms"],
            "done" => clocked!["why"],
            "survivors" => clocked!["n"],
            "log" => clocked!["line"],
            _ => return None,
        })
    }

    /// One fact line, strictly ([`strict`]): one object, known kind, only its fields, no duplicate
    /// or trailing data. The guest clocks are accepted and not returned; see
    /// [`Fact::parse_strict_clocked`].
    pub fn parse_strict(line: &[u8]) -> Result<Fact, String> {
        Fact::parse_strict_clocked(line).map(|(f, _)| f)
    }

    /// [`Fact::parse_strict`], with the line's [`GuestClock`] (empty for a guest that sends
    /// none). A clock that is present must be a whole number of ms.
    pub fn parse_strict_clocked(line: &[u8]) -> Result<(Fact, GuestClock), String> {
        strict::check_tagged(line, "k", Fact::fields).map_err(|e| e.to_string())?;
        let fact = serde_json::from_slice(line).map_err(|e| e.to_string())?;
        let clock = serde_json::from_slice(line).map_err(|e| e.to_string())?;
        Ok((fact, clock))
    }
}

// ---- records
// ---------------------------------------------------------------------------------------------------------

/// One model call recorded by the gateway (`spend.jsonl`, retained as a compatibility filename).
/// Contains raw usage and outcomes only; OpenSwarm does not calculate monetary costs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Spend {
    pub at_ms: i64,
    pub agent: String,
    pub request: String,
    pub route: String,
    pub model: String,
    pub status: u16,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    /// `usage` (from the provider's usage block), `reservation` (usage unknown), `uncertain`
    /// (closed by recovery), `upstream_error` (the provider refused or failed the call before
    /// reporting any usage; nothing charged), `refused`, `mock`
    pub basis: String,
    pub ms: u64,
    /// The ledger call id (the `seq` of its `reserve` record); absent on a refusal, which has no
    /// call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<u64>,
    /// The agent's namespace ([`agent_namespace`], `local` on a run of this host), kept apart
    /// from the canonical `request`; absent for an agent without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ns: Option<String>,
    /// On an `upstream_error` line only: the provider's error type or code (`insufficient_quota`,
    /// `rate_limit_error`, `http_503`), at most 64 bytes of `[A-Za-z0-9_.-]`. Never the error's
    /// message or body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One request the edge handled (`access.jsonl`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Access {
    pub at_ms: i64,
    pub agent: String,
    pub request: String,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub ms: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// One agent connection event at the edge (`connections.jsonl`): a connection taking one of its
/// agent's slots, giving it back, or being refused because every slot was taken. The access log
/// records requests; this records what held the per-agent connection slots, so a burst of new
/// connections can be told from idle keep-alive connections that kept their slots. A diagnostic,
/// not evidence: the log may end in a [`ConnEvent::Truncated`] line, and an edge that crashed
/// leaves `open` lines without their `close`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub at_ms: i64,
    /// The listener's agent: the edge's identity, never anything the guest sent (empty on
    /// `truncated`).
    pub agent: String,
    /// The connection's number, unique within the run's log across edge restarts; an `open` and
    /// its `close` share it (0 on `truncated`).
    pub conn: u64,
    pub event: ConnEvent,
    /// The agent's connections holding a slot just after the event, approximate under concurrent
    /// accepts and closes; on `refused` the agent's slot limit, since every slot was taken (0 on
    /// `truncated`).
    pub open: u32,
    /// `close`: how long the connection held its slot, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// `close`: the requests the connection carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<u64>,
    /// `close`: milliseconds from the end of the connection's last request (or its accept, if it
    /// carried none) to the close; a long one is a keep-alive connection that sat on its slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ms: Option<u64>,
    /// `close`: what ended the connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<ConnClose>,
    /// `refused`: the request id of the refusal's `access.jsonl` line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    /// `truncated`: why the log ends here (at most 256 characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl Connection {
    /// A line with only the fields every event has.
    pub fn new(at_ms: i64, agent: String, conn: u64, event: ConnEvent, open: u32) -> Self {
        Connection {
            at_ms,
            agent,
            conn,
            event,
            open,
            ms: None,
            requests: None,
            idle_ms: None,
            how: None,
            request: None,
            why: None,
        }
    }
}

/// What happened to a connection ([`Connection::event`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnEvent {
    /// Accepted and given a slot.
    Open,
    /// Ended; its slot is free again.
    Close,
    /// Accepted but every slot was taken: answered 429 and closed without a slot.
    Refused,
    /// The last line one edge process writes: the log reached its cap or could not be written, and
    /// the edge, which goes on routing, logs no more connections. A restarted edge may append
    /// more.
    Truncated,
}

/// What ended a connection ([`Connection::how`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnClose {
    /// The guest closed it, or a write to the guest failed.
    Client,
    /// No request arrived within the idle timeout, or, once the connection had carried one, within
    /// the edge's shorter keep-alive limit (`idle_ms` tells which).
    Idle,
    /// The edge stopped accepting requests (shutdown) while the connection was between requests.
    Drain,
    /// The edge's shutdown grace ran out with a request in flight.
    Cut,
    /// A request ended it: `connection: close` from either side, or a refusal that closes.
    Closed,
    /// The edge could not go on: an upstream failed mid-reply, or the edge's records could not
    /// be written.
    Error,
}

/// Canonical JSON: object keys sorted at every level, no whitespace, numbers and strings exactly as
/// the lab's Python writes them (`json.dumps(v, sort_keys=True, separators=(',', ':'))`: floats in
/// `repr` form, non-ASCII escaped). What replay compares and what digests are over; see [`pyjson`].
pub fn canonical(v: &Value) -> String {
    let mut out = String::new();
    pyjson::write_py_json(&mut out, v);
    out
}

/// The digest of a world state record line's `state` (`world/state.jsonl`,
/// `src/docs/reference/run-record.md`): `sha256:<64 lowercase hex>` over its [`canonical`] JSON.
/// The world server writes it, the replay check recomputes and compares it at the same move.
pub fn state_digest(state: &Value) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(canonical(state).as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_id_is_the_short_agent_and_its_counter() {
        assert_eq!(request_id("local/agent-7", 9), "agent-7-9");
        assert_eq!(request_id("agent-7", 1), "agent-7-1");
        assert_eq!(agent_short("local/agent-7"), "agent-7");
        assert_eq!(agent_short("agent-7"), "agent-7");
        assert_eq!(agent_namespace("local/agent-7"), Some("local"));
        assert_eq!(agent_namespace("agent-7"), None);
    }

    #[test]
    fn canonical_sorts_nested_keys() {
        let v: Value =
            serde_json::from_str(r#"{"b":1,"a":{"d":[{"z":1,"y":2}],"c":null}}"#).unwrap();
        assert_eq!(canonical(&v), r#"{"a":{"c":null,"d":[{"y":2,"z":1}]},"b":1}"#);
    }

    #[test]
    fn facts_round_trip() {
        let f: Fact = serde_json::from_str(r#"{"k":"probe","name":"no-net","ok":true}"#).unwrap();
        assert_eq!(f, Fact::Probe { name: "no-net".into(), ok: true, detail: String::new() });
    }

    #[test]
    fn prototype_episode_never_claims_native_accounting() {
        let line = br#"{"k":"prototype-episode","n":1,"launch":"swarm","state":"exited","exit_code":0,"ms":10,"stdout_bytes":0,"stderr_bytes":0,"truncated":false,"agent_procs":0}"#;
        let fact = Fact::parse_strict(line).unwrap();
        assert!(matches!(fact, Fact::PrototypeEpisode { n: 1, agent_procs: 0, .. }));
        assert_eq!(Fact::parse_strict(&serde_json::to_vec(&fact).unwrap()).unwrap(), fact);
        let mut native_claim: Value = serde_json::from_slice(line).unwrap();
        native_claim["cgroup_empty"] = Value::Bool(true);
        assert!(Fact::parse_strict(&serde_json::to_vec(&native_claim).unwrap()).is_err());
    }

    #[test]
    fn new_fact_kinds_encode_as_the_adr_says() {
        assert_eq!(
            serde_json::to_string(&Fact::Facts { v: FACTS_VERSION }).unwrap(),
            r#"{"k":"facts","v":2}"#
        );
        let e = Fact::Episode {
            n: 1,
            launch: "nanocodex".into(),
            state: EpisodeState::ProofFailed,
            exit_code: None,
            signal: Some(9),
            ms: 5,
            stdout_bytes: 1,
            stderr_bytes: 0,
            truncated: false,
            peak_mem_bytes: 2,
            oom_kills: 0,
            pids_max_events: 0,
            cpu_usec: 3,
            escaped: 1,
            cgroup_empty: true,
            agent_procs: 0,
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(
            s.starts_with(
                r#"{"k":"episode","n":1,"launch":"nanocodex","state":"proof-failed","signal":9,"#
            ),
            "{s}"
        );
        assert_eq!(serde_json::from_str::<Fact>(&s).unwrap(), e);
        let keys: Vec<String> = strict::object_keys(s.as_bytes()).unwrap();
        for k in keys.iter().filter(|k| *k != "k") {
            assert!(
                Fact::fields("episode").unwrap().contains(&k.as_str()),
                "{k} is not in the allowlist"
            );
        }
    }

    #[test]
    fn guest_clocks_are_optional_on_every_kind_and_kept() {
        // an old guest: no clocks, still read
        assert_eq!(
            Fact::parse_strict_clocked(br#"{"k":"done","why":"runner exited 0"}"#),
            Ok((Fact::Done { why: "runner exited 0".into() }, GuestClock::default()))
        );
        // a new guest: both kept as written, the fact unchanged
        let (f, c) =
            Fact::parse_strict_clocked(br#"{"k":"ready","up":1234,"guestT":1760400000123}"#)
                .unwrap();
        assert_eq!(f, Fact::Ready);
        assert_eq!(c, GuestClock { up: Some(1234), guest_t: Some(1760400000123) });
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"up":1234,"guestT":1760400000123}"#,
            "the wire names"
        );
        assert_eq!(serde_json::to_string(&GuestClock::default()).unwrap(), "{}");
        assert_eq!(
            Fact::parse_strict(br#"{"k":"timing","phase":"boot","ms":7,"up":7,"guestT":9}"#),
            Ok(Fact::Timing { phase: "boot".into(), ms: 7 })
        );
        for kind in [
            "facts",
            "launches",
            "episode",
            "prototype-episode",
            "runner",
            "world",
            "ready",
            "sealed",
            "restored",
            "bound",
            "probe",
            "timing",
            "done",
            "survivors",
            "log",
        ] {
            let fields = Fact::fields(kind).unwrap();
            assert!(fields.ends_with(&CLOCK_FIELDS), "{kind}: {fields:?}");
        }
        // still strict: a clock is a whole number, once, and nothing else rides along
        assert!(Fact::parse_strict(br#"{"k":"ready","up":"soon"}"#).is_err());
        assert!(Fact::parse_strict(br#"{"k":"ready","up":null}"#).is_err(), "null is not absent");
        assert!(Fact::parse_strict(br#"{"k":"ready","up":1,"guestT":null}"#).is_err());
        assert!(Fact::parse_strict(br#"{"k":"ready","up":-1}"#).is_err());
        assert!(Fact::parse_strict(br#"{"k":"ready","up":1,"up":2}"#)
            .unwrap_err()
            .contains("duplicate"));
        assert!(Fact::parse_strict(br#"{"k":"ready","up":1,"hostT":2}"#)
            .unwrap_err()
            .contains("unknown field"));
    }

    #[test]
    fn strict_parse_refuses_what_serde_would_take() {
        assert_eq!(Fact::parse_strict(br#"{"k":"ready"}"#), Ok(Fact::Ready));
        assert!(Fact::parse_strict(br#"{"k":"ready","forged":true}"#)
            .unwrap_err()
            .contains("unknown field"));
        assert!(Fact::parse_strict(br#"{"k":"survivors","n":0,"n":5}"#)
            .unwrap_err()
            .contains("duplicate"));
        assert!(Fact::parse_strict(br#"{"k":"survivors","n":0} {"k":"ready"}"#)
            .unwrap_err()
            .contains("after"));
        assert!(Fact::parse_strict(br#"{"k":"episode","n":1}"#)
            .unwrap_err()
            .contains("missing field"));
        assert!(Fact::parse_strict(br#"[{"k":"ready"}]"#)
            .unwrap_err()
            .contains("not a JSON object"));
    }
}
