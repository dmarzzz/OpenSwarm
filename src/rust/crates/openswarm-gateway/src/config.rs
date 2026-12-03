//! `gateway.json`: model routing, request bounds, token rate limits and durable usage records.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use serde::Deserialize;

use crate::{
    journal::{Caps, Policy},
    ledger::{default_filesystems, Limits},
    mock::Script,
    secrets::SecretsPolicy,
};

/// Where calls go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Scripted replies, no upstream, no spend.
    Mock,
    /// OpenAI (`/v1/responses`, `/v1/chat/completions`), `Authorization: Bearer`.
    Openai,
    /// Anthropic (`/v1/messages`), `x-api-key`.
    Anthropic,
    /// An OpenAI-compatible proxy (e.g. LiteLLM) serving all three routes; the key, if any, as
    /// `Authorization: Bearer`.
    Upstream,
}

impl Mode {
    /// Default provider endpoint; mock has no upstream and proxies require an explicit URL.
    pub fn default_upstream(self) -> Option<&'static str> {
        match self {
            Self::Openai => Some("https://api.openai.com"),
            Self::Anthropic => Some("https://api.anthropic.com"),
            Self::Mock | Self::Upstream => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Mock => "mock",
            Mode::Openai => "openai",
            Mode::Anthropic => "anthropic",
            Mode::Upstream => "upstream",
        }
    }
}

/// Per-agent request/token limits. `None` is no limit. Monetary pricing and caps are absent;
/// a config naming `agent.usd`, `total_usd` or `prices_file` is refused as unknown.
#[derive(Debug, Clone, Default)]
pub struct AgentLimits {
    pub rpm: Option<u32>,
    pub tpm: Option<u64>,
    /// Every request's output bound is clamped to this (and set to it when absent).
    pub max_output_tokens: u64,
    /// Added to the encoded body bytes for the reserved input: provider framing.
    pub request_overhead_tokens: u64,
    /// Reserved per media part; without it a request carrying media is refused `unbounded_input`.
    pub media_ceiling_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentFile {
    #[serde(default)]
    rpm: Option<u32>,
    #[serde(default)]
    tpm: Option<u64>,
    #[serde(default = "default_max_output")]
    max_output_tokens: u64,
    #[serde(default = "default_overhead")]
    request_overhead_tokens: u64,
    #[serde(default)]
    media_ceiling_tokens: Option<u64>,
}

fn default_max_output() -> u64 {
    openswarm_proto::spec::DEFAULT_MAX_OUTPUT_TOKENS
}
fn default_overhead() -> u64 {
    512
}

/// `gateway.json` `ledger`: the journal's bounds and the filesystems it may live on.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerFile {
    #[serde(default = "default_max_calls")]
    pub max_calls: u64,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    /// `spend.jsonl`'s bound, refusal lines included; reached, the ledger fails (a storage
    /// failure).
    #[serde(default = "default_max_spend_bytes")]
    pub max_spend_bytes: u64,
    /// `bodies.jsonl`'s bound, when bodies are recorded; reached, recording stops (the ledger is
    /// unaffected).
    #[serde(default = "default_max_bodies_bytes")]
    pub max_bodies_bytes: u64,
    #[serde(default = "default_max_record")]
    pub max_record_bytes: u32,
    #[serde(default = "default_filesystems")]
    pub filesystems: Vec<String>,
}

fn default_max_calls() -> u64 {
    100_000
}
fn default_max_bytes() -> u64 {
    192 << 20
}
fn default_max_spend_bytes() -> u64 {
    48 << 20
}
fn default_max_bodies_bytes() -> u64 {
    crate::ledger::DEFAULT_MAX_BODIES_BYTES
}
fn default_max_record() -> u32 {
    crate::journal::DEFAULT_MAX_RECORD_BYTES
}

impl Default for LedgerFile {
    fn default() -> Self {
        LedgerFile {
            max_calls: default_max_calls(),
            max_bytes: default_max_bytes(),
            max_spend_bytes: default_max_spend_bytes(),
            max_bodies_bytes: default_max_bodies_bytes(),
            max_record_bytes: default_max_record(),
            filesystems: default_filesystems(),
        }
    }
}

/// `gateway.json` `limits`: how many model connections and calls may be open at once. Admin
/// capacity is separate.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnLimits {
    #[serde(default = "default_connections")]
    pub connections: usize,
    #[serde(default = "default_calls")]
    pub calls: usize,
}

fn default_connections() -> usize {
    1024
}
fn default_calls() -> usize {
    256
}

impl Default for ConnLimits {
    fn default() -> Self {
        ConnLimits { connections: default_connections(), calls: default_calls() }
    }
}

/// Who may connect: `dev` is the current uid on both sockets; `native` names the registered uids.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(tag = "profile", rename_all = "lowercase", deny_unknown_fields)]
pub enum Peers {
    #[default]
    Dev,
    Native {
        edge_uid: u32,
        coordinator_uid: u32,
        witness_uid: u32,
    },
}

/// The file as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    mode: Mode,
    #[serde(default)]
    key_file: Option<PathBuf>,
    #[serde(default)]
    upstream: Option<String>,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default)]
    agent: Option<AgentFile>,
    #[serde(default)]
    mock_script: Option<PathBuf>,
    #[serde(default = "default_drain")]
    drain_s: f64,
    #[serde(default = "default_timeout")]
    timeout_s: f64,
    #[serde(default = "default_connect_timeout")]
    connect_timeout_s: f64,
    #[serde(default)]
    ledger: LedgerFile,
    #[serde(default)]
    limits: ConnLimits,
    #[serde(default)]
    secrets: SecretsPolicy,
    #[serde(default)]
    peers: Peers,
    /// Write `bodies.jsonl` (crate::bodies). Off unless set.
    #[serde(default)]
    record_bodies: bool,
}

fn default_drain() -> f64 {
    30.0
}
fn default_timeout() -> f64 {
    600.0
}
fn default_connect_timeout() -> f64 {
    10.0
}

/// The provider key. Never printed: `Debug` is redacted and there is no `Display`. Zeroed on drop.
#[derive(Clone)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new(s: String) -> Self {
        Secret(s.into_bytes())
    }
    pub fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        crate::sys::zeroize(&mut self.0);
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(redacted)")
    }
}

/// The resolved configuration. The key file's path is not kept.
#[derive(Debug, Clone)]
pub struct Config {
    pub mode: Mode,
    pub key: Option<Secret>,
    /// Scheme + authority (+ optional path prefix), no trailing slash.
    pub upstream: String,
    /// Allowed models. Empty is "any model", allowed only in mock mode.
    pub models: Vec<String>,
    pub agent: AgentLimits,
    pub script: Script,
    pub drain_s: f64,
    pub timeout_s: f64,
    pub connect_timeout_s: f64,
    pub ledger: Limits,
    pub limits: ConnLimits,
    pub secrets: SecretsPolicy,
    pub peers: Peers,
    /// Whether every settled call's request and response bodies go to `bodies.jsonl`
    /// (crate::bodies).
    pub record_bodies: bool,
}

const MAX_CONFIG_BYTES: u64 = 1 << 20;

fn read_small(path: &Path, what: &str) -> anyhow::Result<String> {
    let meta = std::fs::metadata(path).with_context(|| format!("{what}: cannot stat"))?;
    if meta.len() > MAX_CONFIG_BYTES {
        bail!("{what}: larger than {MAX_CONFIG_BYTES} bytes");
    }
    std::fs::read_to_string(path).with_context(|| format!("{what}: cannot read"))
}

/// A loopback IP literal. Names are not trusted: `localhost` resolves through files and resolvers
/// we do not control.
fn loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Validate routing data without reading credentials, connecting or creating a ledger.
/// Only HTTPS and literal-loopback HTTP are permitted; credentials and queries are never URLs.
pub fn validate_upstream(upstream: &str) -> anyhow::Result<()> {
    let uri: hyper::Uri = upstream.parse().context("gateway.upstream is not a URL")?;
    if uri.authority().is_none() ||
        uri.query().is_some() ||
        uri.authority().is_some_and(|a| a.as_str().contains('@'))
    {
        bail!(
            "gateway.upstream must be scheme://host[:port][/prefix], without credentials or query"
        );
    }
    match uri.scheme_str() {
        Some("https") => Ok(()),
        Some("http") if uri.host().is_some_and(loopback) => Ok(()),
        _ => bail!("gateway.upstream must be https:// unless it is a loopback IP address"),
    }
}

impl Config {
    /// Read `gateway.json` (and the files it names: key, mock script).
    pub fn load(path: &Path) -> anyhow::Result<Config> {
        let text = read_small(path, "gateway config")?;
        Self::from_json(&text)
    }

    pub fn from_json(text: &str) -> anyhow::Result<Config> {
        let f: File = serde_json::from_str(text).context("gateway config")?;
        // The key is read once under the secrets policy; the error never names the content, the
        // path is dropped.
        let key = match &f.key_file {
            Some(p) => {
                let k = crate::secrets::read_secret(p, f.secrets, 4096, 8)
                    .map_err(|e| anyhow::anyhow!("key file: {e}"))?;
                Some(Secret::new(String::from_utf8(k).context("key file: not UTF-8")?))
            }
            None => None,
        };
        if matches!(f.mode, Mode::Openai | Mode::Anthropic) && key.is_none() {
            bail!("mode {:?} needs key_file", f.mode);
        }
        if f.mode != Mode::Mock && f.models.is_empty() {
            bail!("models (the allowlist) must not be empty outside mock mode");
        }
        let upstream = match (f.mode, &f.upstream) {
            (_, Some(u)) => u.trim_end_matches('/').to_string(),
            (Mode::Upstream, None) => bail!("mode upstream needs upstream"),
            (mode, None) => mode.default_upstream().unwrap_or_default().into(),
        };
        if f.mode != Mode::Mock {
            validate_upstream(&upstream)?;
        }
        let script = match &f.mock_script {
            Some(p) => Script::from_json(&read_small(p, "mock script")?)?,
            None => Script::default(),
        };
        for (name, v) in [
            ("drain_s", f.drain_s),
            ("timeout_s", f.timeout_s),
            ("connect_timeout_s", f.connect_timeout_s),
        ] {
            if !(v.is_finite() && v > 0.0 && v <= 86_400.0) {
                bail!("{name} must be in (0, 86400]");
            }
        }
        let agent = match f.agent {
            Some(a) => AgentLimits {
                rpm: a.rpm,
                tpm: a.tpm,
                max_output_tokens: a.max_output_tokens,
                request_overhead_tokens: a.request_overhead_tokens,
                media_ceiling_tokens: a.media_ceiling_tokens,
            },
            None => AgentLimits {
                max_output_tokens: default_max_output(),
                request_overhead_tokens: default_overhead(),
                ..Default::default()
            },
        };
        if agent.max_output_tokens == 0 {
            bail!("agent.max_output_tokens must be positive");
        }
        if f.ledger.max_record_bytes < 512 ||
            f.ledger.max_bytes < u64::from(f.ledger.max_record_bytes) * 8
        {
            bail!("ledger.max_record_bytes must be at least 512 and ledger.max_bytes at least 8 records");
        }
        if f.ledger.max_spend_bytes < 64 << 10 {
            bail!("ledger.max_spend_bytes must be at least 64 KiB");
        }
        if f.ledger.max_bodies_bytes < 4 << 20 {
            bail!("ledger.max_bodies_bytes must be at least 4 MiB");
        }
        if f.limits.connections == 0 || f.limits.calls == 0 {
            bail!("limits.connections and limits.calls must be positive");
        }
        if f.ledger.max_calls == 0 || f.ledger.filesystems.is_empty() {
            bail!("ledger.max_calls must be positive and ledger.filesystems non-empty");
        }
        Ok(Config {
            mode: f.mode,
            key,
            upstream,
            models: f.models,
            agent,
            script,
            drain_s: f.drain_s,
            timeout_s: f.timeout_s,
            connect_timeout_s: f.connect_timeout_s,
            ledger: Limits {
                max_calls: f.ledger.max_calls,
                max_bytes: f.ledger.max_bytes,
                max_spend_bytes: f.ledger.max_spend_bytes,
                max_bodies_bytes: f.ledger.max_bodies_bytes,
                max_record_bytes: f.ledger.max_record_bytes,
                filesystems: f.ledger.filesystems,
            },
            limits: f.limits,
            secrets: f.secrets,
            peers: f.peers,
            record_bodies: f.record_bodies,
        })
    }

    pub fn model_allowed(&self, model: &str) -> bool {
        if self.models.is_empty() {
            return self.mode == Mode::Mock;
        }
        self.models.iter().any(|m| m == model)
    }

    /// Per-agent request and token rate limits.
    pub fn caps(&self) -> Caps {
        Caps { rpm: self.agent.rpm, tpm: self.agent.tpm }
    }

    /// Everything the journal header binds.
    pub fn policy(&self) -> Policy {
        Policy {
            format: crate::journal::FORMAT,
            request_policy: crate::policy::VERSION,
            mode: self.mode.name().into(),
            upstream: self.upstream.clone(),
            models: self.models.clone(),
            caps: self.caps(),
            max_output_tokens: self.agent.max_output_tokens,
            request_overhead_tokens: self.agent.request_overhead_tokens,
            media_ceiling_tokens: self.agent.media_ceiling_tokens,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_and_defaults() {
        let c = Config::from_json(r#"{"mode":"mock"}"#).unwrap();
        assert_eq!(c.agent.max_output_tokens, 4096);
        assert_eq!(c.agent.request_overhead_tokens, 512);
        assert!(c.model_allowed("anything"));
        assert_eq!(c.ledger, Limits::default());
        assert_eq!(c.secrets, SecretsPolicy::Dev);
        assert_eq!(c.peers, Peers::Dev);
        assert!(!c.record_bodies, "bodies are recorded only when the config says so");
        assert!(
            Config::from_json(r#"{"mode":"mock","record_bodies":true}"#).unwrap().record_bodies
        );
        assert!(Config::from_json(r#"{"mode":"mock","ledger":{"max_bodies_bytes":1024}}"#).is_err());
        assert_eq!(
            Config::from_json(r#"{"mode":"openai","models":["m"]}"#).unwrap_err().to_string(),
            "mode Openai needs key_file"
        );
        assert_eq!(
            Config::from_json(r#"{"mode":"upstream","upstream":"http://x"}"#)
                .unwrap_err()
                .to_string(),
            "models (the allowlist) must not be empty outside mock mode"
        );
        assert!(Config::from_json(r#"{"mode":"mock","bogus":1}"#).is_err());
        let c = Config::from_json(
            r#"{"mode":"upstream","upstream":"http://127.0.0.1:9/","models":["m"]}"#,
        )
        .unwrap();
        assert_eq!(c.upstream, "http://127.0.0.1:9");
        assert!(Config::from_json(
            r#"{"mode":"upstream","upstream":"http://[::1]:9","models":["m"]}"#
        )
        .is_ok());
        for u in ["http://localhost:9", "http://10.0.0.1", "ftp://x"] {
            let err = Config::from_json(&format!(
                r#"{{"mode":"upstream","upstream":"{u}","models":["m"]}}"#
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("https"), "{u}: {err}");
        }
        assert!(!c.model_allowed("n"));
    }

    #[test]
    fn monetary_configuration_is_rejected() {
        // Monetary settings are not silently accepted or used.
        for removed in [
            r#"{"mode":"mock","agent":{"usd":0.25}}"#,
            r#"{"mode":"mock","total_usd":"1.5"}"#,
            r#"{"mode":"mock","prices_file":"unused.json"}"#,
        ] {
            let err = format!("{:#}", Config::from_json(removed).unwrap_err());
            assert!(err.contains("unknown field"), "{removed}: {err}");
        }
        let c = Config::from_json(
            r#"{"mode":"mock","ledger":{"max_bytes":1048576,"filesystems":["apfs"]},"peers":{"profile":"native","edge_uid":1,"coordinator_uid":2,"witness_uid":3}}"#,
        )
        .unwrap();
        assert_eq!(c.ledger.max_bytes, 1 << 20);
        assert_eq!(c.peers, Peers::Native { edge_uid: 1, coordinator_uid: 2, witness_uid: 3 });
        assert_eq!(format!("{:?}", Some(Secret::new("sk-live".into()))), "Some(Secret(redacted))");
        let mut p = c.policy();
        let h = p.hash();
        p.models.push("x".into());
        assert_ne!(p.hash(), h);
    }
}
