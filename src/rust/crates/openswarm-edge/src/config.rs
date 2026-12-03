//! `edge.json`: the agents and their listeners, the private upstream sockets, the secret, the
//! limits (docs/EDGE.md).

use std::{
    fmt,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
};

use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeConfig {
    /// Explicit host peer policy. Omitting it is an error, including in development.
    pub auth: EdgeAuth,
    pub agents: Vec<AgentListener>,
    /// The world server's private unix socket (`/world/*`, `/mcp`).
    pub world: PathBuf,
    /// The gateway's private unix socket (`/v1/*`). Absent: `/v1/*` is refused with 503.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<PathBuf>,
    /// The run's edge secret, read with `openswarm_proto::tag::read_secret`. Must not be readable
    /// by group or others.
    pub secret_file: PathBuf,
    #[serde(default)]
    pub limits: Limits,
}

/// The explicitly registered host identities for this edge.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "profile", rename_all = "kebab-case")]
pub enum EdgeAuth {
    /// Unix peers must match the current UID; loopback TCP participant fixtures are allowed.
    /// This is an explicit development profile and never establishes native isolation.
    Development {},
    /// Linux deployment identities. The root helper owns the fixed VM-to-participant relay
    /// mapping.
    NativeLinux {
        /// This edge service's registered nonroot UID.
        edge_uid: u32,
        /// Dedicated group of this edge's root-sealed secret copy (0440 root:edge_gid).
        edge_gid: u32,
        /// Expected world server UID.
        world_uid: u32,
        /// Expected model gateway UID, present exactly when a gateway endpoint is configured.
        gateway_uid: Option<u32>,
        /// Explicit privileged relay authority; never inferred from socket permissions.
        relay: RootRelay,
    },
}

/// Native participant sockets accept only the registered lifecycle helper's fixed relays.
/// The helper must separately authenticate each VMM UID and bind it to its immutable slot.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RootRelay {
    /// The privileged helper (kernel UID 0).
    RootHelper,
}

impl<'de> Deserialize<'de> for RootRelay {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "root-helper" => Ok(Self::RootHelper),
            _ => Err(de::Error::custom("relay must be the string root-helper")),
        }
    }
}

impl<'de> Deserialize<'de> for EdgeAuth {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Serde's empty internally tagged variant accepts extra fields. Read a map explicitly,
        // preserving duplicate keys and field presence, rather than normalizing through a Value.
        struct AuthVisitor;
        impl<'de> Visitor<'de> for AuthVisitor {
            type Value = EdgeAuth;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an explicit edge auth policy object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<EdgeAuth, M::Error> {
                let mut profile: Option<String> = None;
                let mut edge_uid = None;
                let mut edge_gid = None;
                let mut world_uid = None;
                let mut gateway_uid: Option<Option<u32>> = None;
                let mut relay = None;
                while let Some(field) = map.next_key::<String>()? {
                    match field.as_str() {
                        "profile" => auth_field(&mut map, &mut profile, "profile")?,
                        "edge_uid" => auth_field(&mut map, &mut edge_uid, "edge_uid")?,
                        "edge_gid" => auth_field(&mut map, &mut edge_gid, "edge_gid")?,
                        "world_uid" => auth_field(&mut map, &mut world_uid, "world_uid")?,
                        "gateway_uid" => auth_field(&mut map, &mut gateway_uid, "gateway_uid")?,
                        "relay" => auth_field(&mut map, &mut relay, "relay")?,
                        _ => {
                            return Err(de::Error::unknown_field(
                                &field,
                                &[
                                    "profile",
                                    "edge_uid",
                                    "edge_gid",
                                    "world_uid",
                                    "gateway_uid",
                                    "relay",
                                ],
                            ))
                        }
                    }
                }
                match profile.as_deref().ok_or_else(|| de::Error::missing_field("profile"))? {
                    "development" => {
                        if edge_uid.is_some() ||
                            edge_gid.is_some() ||
                            world_uid.is_some() ||
                            gateway_uid.is_some() ||
                            relay.is_some()
                        {
                            return Err(de::Error::custom("development auth accepts only profile"));
                        }
                        Ok(EdgeAuth::Development {})
                    }
                    "native-linux" => Ok(EdgeAuth::NativeLinux {
                        edge_uid: edge_uid.ok_or_else(|| de::Error::missing_field("edge_uid"))?,
                        edge_gid: edge_gid.ok_or_else(|| de::Error::missing_field("edge_gid"))?,
                        world_uid: world_uid
                            .ok_or_else(|| de::Error::missing_field("world_uid"))?,
                        gateway_uid: gateway_uid.flatten(),
                        relay: relay.ok_or_else(|| de::Error::missing_field("relay"))?,
                    }),
                    _ => Err(de::Error::custom("auth profile must be development or native-linux")),
                }
            }
        }
        deserializer.deserialize_map(AuthVisitor)
    }
}

fn auth_field<'de, M: MapAccess<'de>, T: Deserialize<'de>>(
    map: &mut M,
    value: &mut Option<T>,
    name: &'static str,
) -> Result<(), M::Error> {
    if value.is_some() {
        return Err(de::Error::duplicate_field(name));
    }
    *value = Some(map.next_value()?);
    Ok(())
}

/// One agent and the one listener that is its identity. Exactly one of `unix` and `tcp`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentListener {
    pub agent: String,
    /// A unix socket path chosen by the provider (`run/sock/<agent>/edge.sock`, or Firecracker's
    /// `<dir>/v.sock_4000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix: Option<PathBuf>,
    /// A loopback TCP address; the `process` provider only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp: Option<SocketAddr>,
}

/// Per-agent limits. Every agent gets its own buckets and counters with these values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Token bucket refill rate, requests per second.
    pub rps: f64,
    /// Token bucket size.
    pub burst: u32,
    /// `/world/wait` requests open at once (they also take a token).
    pub max_parked_waits: u32,
    /// Open connections at once.
    pub max_connections: u32,
    /// Request line + headers.
    pub max_head_bytes: usize,
    /// Body cap for `/world/*` and `/mcp`.
    pub world_max_body_bytes: u64,
    /// Body cap for `/v1/*`.
    pub model_max_body_bytes: u64,
    /// A connection with no request in flight and no bytes for this long is closed; also the cap
    /// on any single read from or write to the guest, and on upstream silence (streams
    /// included).
    pub idle_timeout_ms: u64,
    /// A keep-alive connection that has carried a request and has none in flight is closed after
    /// this long without a byte, and its slot freed. Shorter than a guest client's own keep-alive
    /// expiry (and the forwarder's 5 s drain, which stands in for a close vsock does not carry),
    /// so an idle connection gives its slot back before a burst needs it. The smaller of this and
    /// `idle_timeout_ms` applies ([`Limits::keepalive_idle`]); the wait for a connection's first
    /// request stays `idle_timeout_ms`.
    pub keepalive_idle_ms: u64,
    /// Whole-request cap (head, body, upstream reply) on world routes, except streams.
    pub request_timeout_ms: u64,
    /// Whole-request cap on `/v1/*`, except streams (a non-streamed completion can take minutes).
    pub model_request_timeout_ms: u64,
}

impl Limits {
    /// How long a connection that has carried a request may sit between requests: the smaller of
    /// `keepalive_idle_ms` and `idle_timeout_ms`.
    pub fn keepalive_idle(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.keepalive_idle_ms.min(self.idle_timeout_ms))
    }
}

/// The ceilings SPEC §4.1 sets. A config may tighten a limit, never loosen one past these (they are
/// the defaults).
pub const MAX_PARKED_WAITS: u32 = 2;
pub const MAX_CONNECTIONS: u32 = 8;
pub const MAX_HEAD_BYTES: usize = 16 * 1024;
pub const WORLD_MAX_BODY_BYTES: u64 = 4 * 1024;
pub const MODEL_MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;
pub const IDLE_TIMEOUT_MS: u64 = 60_000;
/// The default between-requests idle limit ([`Limits::keepalive_idle_ms`]). Not a SPEC §4.1
/// ceiling: a config may raise it to [`IDLE_TIMEOUT_MS`]. 1 s keeps the reuse the 100-agent run
/// r1022-025934 (2026-10-22) showed: back-to-back model calls 4 to 44 ms apart (p0 to p90).
pub const KEEPALIVE_IDLE_MS: u64 = 1_000;

impl Default for Limits {
    fn default() -> Self {
        Self {
            rps: 20.0,
            burst: 40,
            max_parked_waits: MAX_PARKED_WAITS,
            max_connections: MAX_CONNECTIONS,
            max_head_bytes: MAX_HEAD_BYTES,
            world_max_body_bytes: WORLD_MAX_BODY_BYTES,
            model_max_body_bytes: MODEL_MAX_BODY_BYTES,
            idle_timeout_ms: IDLE_TIMEOUT_MS,
            keepalive_idle_ms: KEEPALIVE_IDLE_MS,
            request_timeout_ms: 30_000,
            model_request_timeout_ms: 600_000,
        }
    }
}

impl EdgeConfig {
    pub fn from_json(text: &str) -> Result<Self, String> {
        let c: Self = serde_json::from_str(text).map_err(|e| format!("edge config: {e}"))?;
        c.validate()?;
        Ok(c)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_auth()?;
        if self.agents.is_empty() {
            return Err("edge config: no agents".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        // Two agents on one endpoint would share an identity: the second bind would replace the
        // first socket.
        let mut unix = std::collections::BTreeMap::new();
        let mut tcp = std::collections::BTreeMap::new();
        for p in std::iter::once(&self.world).chain(&self.gateway) {
            unix.insert(lexical(p), "an upstream socket");
        }
        for a in &self.agents {
            if !valid_agent(&a.agent) {
                return Err(format!(
                    "edge config: bad agent id {:?} (1-64 of [A-Za-z0-9._/-])",
                    a.agent
                ));
            }
            if !seen.insert(a.agent.as_str()) {
                return Err(format!("edge config: agent {} listed twice", a.agent));
            }
            match (&a.unix, &a.tcp) {
                (Some(_), None) => {}
                (None, Some(addr)) if addr.ip().is_loopback() => {}
                (None, Some(addr)) => {
                    return Err(format!("edge config: {}: tcp {addr} is not loopback", a.agent))
                }
                _ => return Err(format!("edge config: {}: exactly one of unix, tcp", a.agent)),
            }
            let taken = match (&a.unix, &a.tcp) {
                (Some(p), _) => unix.insert(lexical(p), a.agent.as_str()),
                // Port 0 asks the kernel for a fresh port, so it never collides.
                (_, Some(addr)) if addr.port() != 0 => tcp.insert(*addr, a.agent.as_str()),
                _ => None,
            };
            if let Some(other) = taken {
                return Err(format!(
                    "edge config: {}: listener is already used by {other}",
                    a.agent
                ));
            }
        }
        let l = &self.limits;
        if !(l.rps.is_finite() && l.rps > 0.0) {
            return Err("edge config: limits.rps must be > 0".into());
        }
        if l.burst == 0 {
            return Err("edge config: limits.burst must be ≥ 1".into());
        }
        if !(1..=MAX_PARKED_WAITS).contains(&l.max_parked_waits) {
            return Err(format!(
                "edge config: limits.max_parked_waits must be in 1..={MAX_PARKED_WAITS}"
            ));
        }
        if !(1..=MAX_CONNECTIONS).contains(&l.max_connections) {
            return Err(format!(
                "edge config: limits.max_connections must be in 1..={MAX_CONNECTIONS}"
            ));
        }
        if !(256..=MAX_HEAD_BYTES).contains(&l.max_head_bytes) {
            return Err(format!(
                "edge config: limits.max_head_bytes must be in 256..={MAX_HEAD_BYTES}"
            ));
        }
        if l.world_max_body_bytes > WORLD_MAX_BODY_BYTES ||
            l.model_max_body_bytes > MODEL_MAX_BODY_BYTES
        {
            return Err(format!(
                "edge config: limits.world_max_body_bytes ≤ {WORLD_MAX_BODY_BYTES}, model_max_body_bytes ≤ {MODEL_MAX_BODY_BYTES}"
            ));
        }
        if !(1..=IDLE_TIMEOUT_MS).contains(&l.idle_timeout_ms) {
            return Err(format!(
                "edge config: limits.idle_timeout_ms must be in 1..={IDLE_TIMEOUT_MS}"
            ));
        }
        if !(1..=IDLE_TIMEOUT_MS).contains(&l.keepalive_idle_ms) {
            return Err(format!(
                "edge config: limits.keepalive_idle_ms must be in 1..={IDLE_TIMEOUT_MS}"
            ));
        }
        if l.request_timeout_ms == 0 || l.model_request_timeout_ms == 0 {
            return Err("edge config: timeouts must be > 0".into());
        }
        Ok(())
    }

    fn validate_auth(&self) -> Result<(), String> {
        let EdgeAuth::NativeLinux { edge_uid, edge_gid, world_uid, gateway_uid, .. } = self.auth
        else {
            return Ok(());
        };
        if edge_uid == 0 || world_uid == 0 || gateway_uid == Some(0) {
            return Err("edge config: native service UIDs must be nonzero".into());
        }
        if edge_gid == 0 {
            return Err("edge config: native edge secret GID must be nonzero".into());
        }
        if edge_uid == world_uid || gateway_uid == Some(edge_uid) || gateway_uid == Some(world_uid)
        {
            return Err("edge config: native service UIDs must be distinct".into());
        }
        if self.gateway.is_some() != gateway_uid.is_some() {
            return Err(
                "edge config: native gateway endpoint and UID must both be present or absent"
                    .into(),
            );
        }
        if self.gateway.as_ref().is_some_and(|g| lexical(g) == lexical(&self.world)) {
            return Err("edge config: native world and gateway endpoints must differ".into());
        }
        if self.agents.iter().any(|a| a.tcp.is_some()) {
            return Err("edge config: native participant listeners must be Unix sockets".into());
        }
        for path in std::iter::once(&self.world)
            .chain(&self.gateway)
            .chain(self.agents.iter().filter_map(|a| a.unix.as_ref()))
        {
            if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
                return Err(
                    "edge config: native endpoints must be absolute without parent traversal"
                        .into(),
                );
            }
        }
        Ok(())
    }
}

/// `p` with `.` and repeated separators folded, so `/a/./b` and `/a//b` compare equal to `/a/b`. A
/// relative path stays relative (it can only collide with the same relative spelling). `..` is
/// kept: folding it needs the filesystem, and bind refuses a live socket anyway.
fn lexical(p: &Path) -> PathBuf {
    p.components().collect()
}

/// Agent ids go into headers and the tag's message, so they are a closed, newline-free alphabet.
pub fn valid_agent(s: &str) -> bool {
    !s.is_empty() &&
        s.len() <= 64 &&
        s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native_config() -> serde_json::Value {
        serde_json::json!({
            "auth": {"profile": "native-linux", "edge_uid": 2000, "edge_gid": 3000, "world_uid": 2001,
                "gateway_uid": 2002, "relay": "root-helper"},
            "agents": [{"agent": "a", "unix": "/run/swarm/a.sock"}],
            "world": "/run/swarm/world.sock", "gateway": "/run/swarm/gateway.sock",
            "secret_file": "/run/swarm/edge.secret"
        })
    }

    #[test]
    fn auth_policy_rejects_duplicate_fields_positional_arrays_and_extra_development_fields() {
        for invalid in [
            r#"{"profile":"development","profile":"development"}"#,
            r#"{"profile":"development","gateway_uid":null}"#,
            r#"["development"]"#,
            r#"["native-linux",2000,2001,null,"root-helper"]"#,
            r#"{"profile":"native-linux","edge_uid":2000,"world_uid":2001,"gateway_uid":null,"gateway_uid":null,"relay":"root-helper"}"#,
            r#"{"profile":"native-linux","edge_uid":2000,"edge_uid":2000,"world_uid":2001,"relay":"root-helper"}"#,
            r#"{"profile":"native-linux","edge_uid":2000,"world_uid":2001,"relay":{"root-helper":null}}"#,
            r#"{"profile":"development"} trailing"#,
        ] {
            assert!(serde_json::from_str::<EdgeAuth>(invalid).is_err(), "accepted {invalid}");
        }
        for valid in [
            EdgeAuth::Development {},
            EdgeAuth::NativeLinux {
                edge_uid: 2000,
                edge_gid: 3000,
                world_uid: 2001,
                gateway_uid: None,
                relay: RootRelay::RootHelper,
            },
        ] {
            let encoded = serde_json::to_string(&valid).unwrap();
            assert_eq!(serde_json::from_str::<EdgeAuth>(&encoded).unwrap(), valid);
        }
    }

    #[test]
    fn native_auth_requires_explicit_distinct_service_and_relay_identities() {
        let config = native_config();
        assert!(EdgeConfig::from_json(&config.to_string()).is_ok());
        let mut zero_gid = config.clone();
        zero_gid["auth"]["edge_gid"] = serde_json::json!(0);
        assert_eq!(
            EdgeConfig::from_json(&zero_gid.to_string()).unwrap_err(),
            "edge config: native edge secret GID must be nonzero"
        );
        let mut without_gateway = config.clone();
        without_gateway.as_object_mut().unwrap().remove("gateway");
        without_gateway["auth"].as_object_mut().unwrap().remove("gateway_uid");
        assert!(EdgeConfig::from_json(&without_gateway.to_string()).is_ok());

        let mut bad = config.clone();
        bad.as_object_mut().unwrap().remove("auth");
        assert!(EdgeConfig::from_json(&bad.to_string())
            .unwrap_err()
            .contains("missing field `auth`"));
        for field in ["edge_uid", "edge_gid", "world_uid", "relay"] {
            let mut bad = config.clone();
            bad["auth"].as_object_mut().unwrap().remove(field);
            assert!(EdgeConfig::from_json(&bad.to_string()).is_err(), "{field}");
        }
        for field in ["edge_uid", "world_uid", "gateway_uid"] {
            let mut bad = config.clone();
            bad["auth"][field] = serde_json::json!(0);
            assert_eq!(
                EdgeConfig::from_json(&bad.to_string()).unwrap_err(),
                "edge config: native service UIDs must be nonzero"
            );
        }
        for (field, other) in
            [("world_uid", "edge_uid"), ("gateway_uid", "edge_uid"), ("gateway_uid", "world_uid")]
        {
            let mut bad = config.clone();
            bad["auth"][field] = config["auth"][other].clone();
            assert_eq!(
                EdgeConfig::from_json(&bad.to_string()).unwrap_err(),
                "edge config: native service UIDs must be distinct"
            );
        }
        for field in ["gateway", "auth"] {
            let mut bad = config.clone();
            if field == "gateway" {
                bad.as_object_mut().unwrap().remove("gateway");
            } else {
                bad["auth"].as_object_mut().unwrap().remove("gateway_uid");
            }
            assert_eq!(
                EdgeConfig::from_json(&bad.to_string()).unwrap_err(),
                "edge config: native gateway endpoint and UID must both be present or absent"
            );
        }
        for invalid in [
            serde_json::json!({"profile": "development", "world_uid": 1}),
            serde_json::json!({"profile": "development", "unknown": true}),
            serde_json::json!({"profile": "native-linux", "edge_uid": 1, "world_uid": 2,
                "gateway_uid": 3, "relay": "current-user"}),
            serde_json::json!(["development"]),
        ] {
            let mut bad = config.clone();
            bad["auth"] = invalid;
            assert!(EdgeConfig::from_json(&bad.to_string()).is_err());
        }
    }

    #[test]
    fn native_auth_refuses_tcp_and_ambiguous_socket_paths() {
        let config = native_config();
        let mut bad = config.clone();
        bad["agents"][0] = serde_json::json!({"agent":"a", "tcp":"127.0.0.1:0"});
        assert_eq!(
            EdgeConfig::from_json(&bad.to_string()).unwrap_err(),
            "edge config: native participant listeners must be Unix sockets"
        );
        for path in ["relative.sock", "/run/a/../b.sock"] {
            for field in ["world", "gateway", "participant"] {
                let mut bad = config.clone();
                if field == "participant" {
                    bad["agents"][0]["unix"] = serde_json::json!(path);
                } else {
                    bad[field] = serde_json::json!(path);
                }
                assert_eq!(
                    EdgeConfig::from_json(&bad.to_string()).unwrap_err(),
                    "edge config: native endpoints must be absolute without parent traversal"
                );
            }
        }
        let mut bad = config.clone();
        bad["gateway"] = serde_json::json!("/run/swarm/./world.sock");
        assert_eq!(
            EdgeConfig::from_json(&bad.to_string()).unwrap_err(),
            "edge config: native world and gateway endpoints must differ"
        );
        let mut bad = config.clone();
        bad["agents"][0]["unix"] = config["world"].clone();
        assert!(EdgeConfig::from_json(&bad.to_string())
            .unwrap_err()
            .contains("listener is already used"));
    }

    #[test]
    fn parses_and_refuses() {
        let ok = r#"{"auth":{"profile":"development"},"agents":[{"agent":"agent-1","unix":"/tmp/a/edge.sock"},{"agent":"agent-2","tcp":"127.0.0.1:41001"}],
            "world":"/tmp/w.sock","secret_file":"/tmp/s","limits":{"rps":5}}"#;
        let c = EdgeConfig::from_json(ok).unwrap();
        assert_eq!(c.limits.rps, 5.0);
        assert_eq!(c.limits.burst, 40);
        assert_eq!(c.limits.keepalive_idle(), std::time::Duration::from_secs(1));
        // the between-requests limit never outlasts the idle timeout
        let short = Limits { idle_timeout_ms: 300, ..Limits::default() };
        assert_eq!(short.keepalive_idle(), std::time::Duration::from_millis(300));
        let bad = [
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","tcp":"0.0.0.0:1"}],"world":"/w","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x","tcp":"127.0.0.1:1"}],"world":"/w","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a\nb","unix":"/x"}],"world":"/w","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"},{"agent":"a","unix":"/y"}],"world":"/w","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","extra":1}"#,
            r#"{"auth":{"profile":"development"},"agents":[],"world":"/w","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/d/x"},{"agent":"b","unix":"/d/./x"}],"world":"/w","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/d/x"},{"agent":"b","unix":"/d//x"}],"world":"/w","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/w"}],"world":"/w","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/g"}],"world":"/w","gateway":"/g","secret_file":"/s"}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","tcp":"127.0.0.1:41001"},{"agent":"b","tcp":"127.0.0.1:41001"}],
                "world":"/w","secret_file":"/s"}"#,
            // Above the SPEC §4.1 ceilings.
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","limits":{"max_head_bytes":16385}}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","limits":{"max_parked_waits":3}}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","limits":{"max_connections":9}}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","limits":{"world_max_body_bytes":4097}}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s",
                "limits":{"model_max_body_bytes":4194305}}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","limits":{"idle_timeout_ms":60001}}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","limits":{"stream_idle_timeout_ms":1}}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","limits":{"keepalive_idle_ms":0}}"#,
            r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","unix":"/x"}],"world":"/w","secret_file":"/s","limits":{"keepalive_idle_ms":60001}}"#,
        ];
        let zeros = r#"{"auth":{"profile":"development"},"agents":[{"agent":"a","tcp":"127.0.0.1:0"},{"agent":"b","tcp":"127.0.0.1:0"}],
            "world":"/w","secret_file":"/s"}"#;
        assert!(EdgeConfig::from_json(zeros).is_ok());
        for b in bad {
            assert!(EdgeConfig::from_json(b).is_err(), "{b}");
        }
    }
}
