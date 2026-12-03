//! Versioned, strict lifecycle messages containing only registered identities.

use openswarm_proto::Fact;
use serde::{de, Deserialize, Deserializer, Serialize};

/// Maximum encoded request bytes, excluding the four-byte length prefix.
pub const MAX_REQUEST: usize = 16 * 1024;
/// Maximum encoded response bytes, excluding the four-byte length prefix.
pub const MAX_RESPONSE: usize = 256 * 1024;
/// Maximum facts in one response, in addition to the encoded-byte bound.
pub const MAX_PAGE_FACTS: usize = 64;
pub(crate) const HOST_RELAY_FAULT: &str = "world relay rejected a second connection";
pub(crate) const HOST_FAULT_BYTES: usize = 256;

macro_rules! identity {
    ($name:ident, $bytes:literal, $description:literal) => {
        #[doc = $description]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Construct the identity from its fixed-length binary value.
            pub fn from_bytes(value: [u8; $bytes]) -> Self {
                Self(hex::encode(value))
            }

            /// Its canonical lowercase hexadecimal representation.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                if value.len() != $bytes * 2 ||
                    !value
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                {
                    return Err(de::Error::custom(concat!(
                        stringify!($name),
                        ": invalid canonical identity"
                    )));
                }
                Ok(Self(value))
            }
        }
    };
}

identity!(RecipeDigest, 32, "SHA-256 of a frozen root-registered recipe; never a path.");
identity!(
    Handle,
    16,
    "Root-generated opaque VM identity, additionally scoped to its authenticated owner."
);
identity!(RequestId, 16, "START idempotency identity; its first registered recipe is immutable.");

/// The only supported version; deserialization refuses every other value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Version {
    /// Local helper protocol version one.
    #[serde(rename = "openswarm.lifecycle.v1")]
    V1,
}

/// A registered guest's trust role. Live and replay worlds have distinct handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// One participant's guest-side episode loop.
    Agent,
    /// The untrusted live world reducer.
    LiveWorld,
    /// A fresh, independent replay of an untrusted world.
    ReplayWorld,
    /// A root-initiated pristine template build (receipt protocol v2 only).
    Template,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// How a client identifies one of its previously registered resources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case", deny_unknown_fields)]
pub enum Selector {
    /// An acknowledged root-owned VM handle.
    Handle { handle: Handle },
    /// Resolve a START whose reply may have been lost; this never relaunches it.
    Request { request_id: RequestId },
}

/// Fixed operations. Identity, paths, argv and VM settings are absent by design.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "SCREAMING_SNAKE_CASE", deny_unknown_fields)]
pub enum Command {
    /// Read public metadata for an authorized recipe.
    Describe { recipe: RecipeDigest },
    /// Create at most one VM for this registered idempotency identity. `warm` restores from the
    /// root-listed template for the recipe's limits (`docs/RUST_SNAPSHOTS.md` §2); it is omitted
    /// on the wire when false, so a cold START is byte-identical to v1.
    Start {
        recipe: RecipeDigest,
        request_id: RequestId,
        #[serde(default, skip_serializing_if = "is_false")]
        warm: bool,
    },
    /// Read retained state without executing work.
    Status { target: Selector },
    /// Read retained root facts; a cursor is not an acknowledgement of cleanup.
    Facts { handle: Handle, cursor: u64 },
    /// Cancel creation and independently stop an owned resource.
    Stop { target: Selector },
}

/// One request per authenticated connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Exact protocol version.
    pub protocol: Version,
    /// One fixed verb.
    pub command: Command,
}

impl Request {
    /// Construct a request using the supported version.
    pub fn new(command: Command) -> Self {
        Self { protocol: Version::V1, command }
    }
}

/// Durable ownership state; a failure never relinquishes cleanup ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Registered,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
    /// v2: a template build between the seal and `/snapshot/create`.
    Sealing,
    /// v2: template outputs moved, manifest not yet renamed.
    Publishing,
    /// v2: a restored clone in `template-wait`, no identity yet.
    Parked,
    /// v2: `RestoreBind` sent, `ready` not yet seen.
    Binding,
    /// v2: a template leaving the root list; no new restores.
    Retiring,
}

/// Safe error categories. No private host path or arbitrary diagnostic is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Refused,
    Busy,
    Invalid,
    UnknownOutcome,
    CleanupIncomplete,
    StorageFailed,
    EvidenceIncomplete,
}

/// Completeness of the separate, VM/role-bound root facts stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactsState {
    Pending,
    Streaming,
    Complete,
    Missing,
    Failed,
}

/// Independent host observations. Every field must be true for cleanup success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostReadback {
    pub vmm_gone: bool,
    pub cgroup_removed: bool,
    pub jail_removed: bool,
    pub namespace_removed: bool,
    pub uid_claim_released: bool,
    pub uid_processes_gone: bool,
    pub tasks_drained: bool,
    pub transient_files_removed: bool,
}

impl HostReadback {
    /// This says nothing about guest facts or episode completion.
    pub fn complete(&self) -> bool {
        self.vmm_gone &&
            self.cgroup_removed &&
            self.jail_removed &&
            self.namespace_removed &&
            self.uid_claim_released &&
            self.uid_processes_gone &&
            self.tasks_drained &&
            self.transient_files_removed
    }
}

/// Retained VM status, bound to the recipe and guest-root facts role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub handle: Handle,
    pub request_id: RequestId,
    pub recipe: RecipeDigest,
    pub role: Role,
    pub state: State,
    pub failure: Option<Failure>,
    pub facts: FactsState,
    pub readback: Option<HostReadback>,
    /// Domain-separated digest of the immutable root startup receipt.
    pub startup: Option<RecipeDigest>,
}

/// Frozen public recipe metadata; the root's private paths are never included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicRecipe {
    pub recipe: RecipeDigest,
    pub run: String,
    pub participant: String,
    pub role: Role,
    pub image_sha256: RecipeDigest,
    pub launches_digest: RecipeDigest,
    pub settings_sha256: RecipeDigest,
    pub cpus: u32,
    pub memory_mib: u32,
}

/// One bounded ordered page. The server pins the source to this VM and role.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactsPage {
    pub handle: Handle,
    pub role: Role,
    pub cursor: u64,
    pub next_cursor: u64,
    pub state: FactsState,
    pub facts: Vec<RootFact>,
}

/// Strict wire representation of facts from the VM/role-bound guest-root channel.
/// Parsing this type establishes a schema, not the authority of its sender.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "lowercase", deny_unknown_fields)]
pub enum RootFact {
    World {
        bundle_sha256: String,
        python: String,
        sdk_sha256: String,
    },
    Facts {
        v: u32,
    },
    Launches {
        digest: String,
    },
    Episode {
        n: u32,
        launch: String,
        state: openswarm_proto::EpisodeState,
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
    Runner {
        n: u32,
        why: String,
        moves: u64,
    },
    Ready {},
    Sealed {
        cohort_empty: bool,
        no_workload_started: bool,
        vmgenid_bound: bool,
        vmfork_notifications: u64,
        facts_reset: bool,
    },
    Restored {
        generation: u64,
    },
    Bound {
        boot_id: String,
        random_sample: String,
        realtime_s: i64,
    },
    Probe {
        name: String,
        ok: bool,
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

impl From<Fact> for RootFact {
    fn from(fact: Fact) -> Self {
        match fact {
            Fact::World { bundle_sha256, python, sdk_sha256 } => {
                Self::World { bundle_sha256, python, sdk_sha256 }
            }
            Fact::Facts { v } => Self::Facts { v },
            Fact::Launches { digest } => Self::Launches { digest },
            Fact::Runner { n, why, moves } => Self::Runner { n, why, moves },
            // Prototype evidence cannot satisfy the native lifecycle protocol. Converting it
            // to a failed probe preserves the infallible wire adapter while failing admission.
            Fact::PrototypeEpisode { .. } => Self::Probe {
                name: "native/prototype-evidence".into(),
                ok: false,
                detail: "Docker prototype evidence is invalid on a native guest".into(),
            },
            Fact::Episode {
                n,
                launch,
                state,
                exit_code,
                signal,
                ms,
                stdout_bytes,
                stderr_bytes,
                truncated,
                peak_mem_bytes,
                oom_kills,
                pids_max_events,
                cpu_usec,
                escaped,
                cgroup_empty,
                agent_procs,
            } => Self::Episode {
                n,
                launch,
                state,
                exit_code,
                signal,
                ms,
                stdout_bytes,
                stderr_bytes,
                truncated,
                peak_mem_bytes,
                oom_kills,
                pids_max_events,
                cpu_usec,
                escaped,
                cgroup_empty,
                agent_procs,
            },
            Fact::Ready => Self::Ready {},
            Fact::Sealed {
                cohort_empty,
                no_workload_started,
                vmgenid_bound,
                vmfork_notifications,
                facts_reset,
            } => Self::Sealed {
                cohort_empty,
                no_workload_started,
                vmgenid_bound,
                vmfork_notifications,
                facts_reset,
            },
            Fact::Restored { generation } => Self::Restored { generation },
            Fact::Bound { boot_id, random_sample, realtime_s } => {
                Self::Bound { boot_id, random_sample, realtime_s }
            }
            Fact::Probe { name, ok, detail } => Self::Probe { name, ok, detail },
            Fact::Timing { phase, ms } => Self::Timing { phase, ms },
            Fact::Done { why } => Self::Done { why },
            Fact::Survivors { n } => Self::Survivors { n },
            Fact::Log { line } => Self::Log { line },
        }
    }
}

impl From<RootFact> for Fact {
    fn from(fact: RootFact) -> Self {
        match fact {
            RootFact::World { bundle_sha256, python, sdk_sha256 } => {
                Self::World { bundle_sha256, python, sdk_sha256 }
            }
            RootFact::Facts { v } => Self::Facts { v },
            RootFact::Launches { digest } => Self::Launches { digest },
            RootFact::Runner { n, why, moves } => Self::Runner { n, why, moves },
            RootFact::Episode {
                n,
                launch,
                state,
                exit_code,
                signal,
                ms,
                stdout_bytes,
                stderr_bytes,
                truncated,
                peak_mem_bytes,
                oom_kills,
                pids_max_events,
                cpu_usec,
                escaped,
                cgroup_empty,
                agent_procs,
            } => Self::Episode {
                n,
                launch,
                state,
                exit_code,
                signal,
                ms,
                stdout_bytes,
                stderr_bytes,
                truncated,
                peak_mem_bytes,
                oom_kills,
                pids_max_events,
                cpu_usec,
                escaped,
                cgroup_empty,
                agent_procs,
            },
            RootFact::Ready {} => Self::Ready,
            RootFact::Sealed {
                cohort_empty,
                no_workload_started,
                vmgenid_bound,
                vmfork_notifications,
                facts_reset,
            } => Self::Sealed {
                cohort_empty,
                no_workload_started,
                vmgenid_bound,
                vmfork_notifications,
                facts_reset,
            },
            RootFact::Restored { generation } => Self::Restored { generation },
            RootFact::Bound { boot_id, random_sample, realtime_s } => {
                Self::Bound { boot_id, random_sample, realtime_s }
            }
            RootFact::Probe { name, ok, detail } => Self::Probe { name, ok, detail },
            RootFact::Timing { phase, ms } => Self::Timing { phase, ms },
            RootFact::Done { why } => Self::Done { why },
            RootFact::Survivors { n } => Self::Survivors { n },
            RootFact::Log { line } => Self::Log { line },
        }
    }
}

impl FactsPage {
    /// Validate page arithmetic/count without treating a terminal state as proof.
    pub fn valid_bounds(&self) -> bool {
        self.facts.len() <= MAX_PAGE_FACTS &&
            self.cursor.checked_add(self.facts.len() as u64) == Some(self.next_cursor)
    }
}

/// A typed reply; lifecycle success and evidence completeness remain separate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Described { recipe: PublicRecipe },
    Started { status: Status },
    Status { status: Status },
    Facts { page: FactsPage },
    Stopped { status: Status },
    Refused { code: Failure },
}

/// One versioned response to one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub protocol: Version,
    pub reply: Reply,
}

impl Response {
    /// Construct a response using the supported version.
    pub fn new(reply: Reply) -> Self {
        Self { protocol: Version::V1, reply }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unregistered_authority_fields_and_duplicate_keys_are_invalid() {
        let valid = serde_json::to_string(&Request::new(Command::Start {
            recipe: RecipeDigest::from_bytes([1; 32]),
            request_id: RequestId::from_bytes([2; 16]),
            warm: false,
        }))
        .unwrap();
        assert!(serde_json::from_str::<Request>(&valid).is_ok());
        assert!(!valid.contains("\"warm\""), "a cold START is byte-identical to v1: {valid}");
        let warm =
            valid.replacen(r#""operation":"START","#, r#""operation":"START","warm":true,"#, 1);
        assert!(matches!(
            serde_json::from_str::<Request>(&warm).unwrap().command,
            Command::Start { warm: true, .. }
        ));
        for extra in [r#""uid":0"#, r#""path":"/bin/sh""#, r#""argv":[]"#] {
            let invalid = valid.replacen("{", &format!("{{{extra},"), 1);
            assert!(serde_json::from_str::<Request>(&invalid).is_err());
        }
        let duplicate =
            valid.replace(r#""operation":"START""#, r#""operation":"START","operation":"STOP""#);
        assert!(serde_json::from_str::<Request>(&duplicate).is_err());
        assert!(serde_json::from_str::<Request>(&valid.replace("lifecycle.v1", "lifecycle.v2"))
            .is_err());
        assert!(serde_json::from_str::<Request>(&valid.replace("START", "EXEC")).is_err());
    }

    #[test]
    fn identities_reject_paths_case_aliases_and_wrong_lengths() {
        for value in ["../x".to_owned(), "A".repeat(32), "f".repeat(31), "g".repeat(32)] {
            assert!(serde_json::from_value::<Handle>(serde_json::json!(value)).is_err());
        }
        let handle = Handle::from_bytes([255; 16]);
        assert_eq!(handle.as_str(), "f".repeat(32));
        assert_eq!(
            serde_json::from_value::<Handle>(serde_json::to_value(&handle).unwrap()).unwrap(),
            handle
        );
    }

    #[test]
    fn host_cleanup_does_not_fill_missing_guest_evidence() {
        let readback = HostReadback {
            vmm_gone: true,
            cgroup_removed: true,
            jail_removed: true,
            namespace_removed: true,
            uid_claim_released: true,
            uid_processes_gone: true,
            tasks_drained: true,
            transient_files_removed: true,
        };
        assert!(readback.complete());
        let status = Status {
            handle: Handle::from_bytes([1; 16]),
            request_id: RequestId::from_bytes([3; 16]),
            recipe: RecipeDigest::from_bytes([2; 32]),
            role: Role::Agent,
            state: State::Stopped,
            failure: Some(Failure::EvidenceIncomplete),
            facts: FactsState::Missing,
            readback: Some(readback),
            startup: None,
        };
        let decoded: Status =
            serde_json::from_slice(&serde_json::to_vec(&status).unwrap()).unwrap();
        assert_eq!(decoded.facts, FactsState::Missing);
        assert_eq!(decoded.failure, Some(Failure::EvidenceIncomplete));
    }

    #[test]
    fn fact_pages_reject_gaps_overflow_and_excess_count() {
        let mut page = FactsPage {
            handle: Handle::from_bytes([1; 16]),
            role: Role::Agent,
            cursor: 0,
            next_cursor: 1,
            state: FactsState::Streaming,
            facts: vec![RootFact::Ready {}],
        };
        assert!(page.valid_bounds());
        page.next_cursor = 2;
        assert!(!page.valid_bounds());
        page.cursor = u64::MAX;
        page.next_cursor = 0;
        assert!(!page.valid_bounds());
        page.cursor = 0;
        page.facts = vec![RootFact::Ready {}; MAX_PAGE_FACTS + 1];
        page.next_cursor = page.facts.len() as u64;
        assert!(!page.valid_bounds());
    }

    #[test]
    fn fact_schema_refuses_forged_fields_and_preserves_known_values() {
        assert!(serde_json::from_slice::<RootFact>(br#"{"k":"ready","uid":0}"#).is_err());
        assert!(serde_json::from_slice::<RootFact>(br#"{"k":"survivors","n":0,"uid":0}"#).is_err());
        assert!(serde_json::from_slice::<RootFact>(br#"{"k":"survivors","n":0,"n":9}"#).is_err());
        let fact = Fact::Probe { name: "root/no-iface".into(), ok: true, detail: "lo".into() };
        assert_eq!(Fact::from(RootFact::from(fact.clone())), fact);
    }

    #[test]
    fn prototype_evidence_cannot_satisfy_native_episode_proof() {
        let fact = Fact::PrototypeEpisode {
            n: 1,
            launch: "scripted".into(),
            state: openswarm_proto::EpisodeState::Exited,
            exit_code: Some(0),
            signal: None,
            ms: 1,
            stdout_bytes: 0,
            stderr_bytes: 0,
            truncated: false,
            agent_procs: 0,
        };
        assert!(serde_json::from_value::<RootFact>(serde_json::to_value(&fact).unwrap()).is_err());
        assert!(matches!(RootFact::from(fact), RootFact::Probe { ok: false, .. }));
    }
}
