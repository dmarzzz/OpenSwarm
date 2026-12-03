//! Shared fixed Echo workload request and descriptor constructors.
//!
//! The guest sender and trusted gateway comparison use one settings/template owner.
//! These pure constructors are not an archive schema, runtime provenance or acceptance.

use crate::benchmark_decision;
use serde_json::{json, Value};
use std::time::Duration;

pub const EPISODES: u32 = 3;
pub const DECISIONS: u32 = 10;
pub const ITEMS: u32 = 10;
pub const ATTEMPTS_PER_EPISODE: u32 = 12;
pub const WAIT_LEAD_MS: u64 = 50;
pub const MESSAGE_INTERVAL_MS: u64 = 2000;
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(40);
pub const MAX_REPLY: usize = benchmark_decision::MAX_RESPONSE_BYTES;
pub const MAX_DECISION: usize = benchmark_decision::MAX_DECISION_BYTES;
pub const MODEL_ROUTE: &str = "/v1/responses";
pub const INPUT_TEMPLATE: &str = "Order the ten Echo work items 0 through 9. Choose a permutation; each item must appear exactly once. Return only the required JSON object. Work: {agent}, episode {episode}, decision {decision}.";
pub const FIXTURE: &str = "openswarm-perf-echo-v1";

// Settings have one owner: both requests and the reviewed descriptor use this value.
fn model_settings() -> Value {
    json!({
        "stream": false, "store": false, "max_output_tokens": 128,
        "reasoning": {"effort": "none"}, "service_tier": "default",
        "text": {"format": {"type": "json_schema", "name": "echo_order", "strict": true,
            "schema": {"type": "object", "properties": {"order": {"type": "array", "items": {"type": "integer", "minimum": 0, "maximum": 9}, "minItems": 10, "maxItems": 10}}, "required": ["order"], "additionalProperties": false}}}
    })
}

fn model_metadata(agent: &str, episode: &str, index: &str, retry: &str) -> Value {
    json!({"fixture": FIXTURE, "agent": agent, "episode": episode, "index": index, "retry": retry})
}

/// The fixed request recipe carried by the guest descriptor.
pub fn recipe() -> Value {
    json!({
        "version": "openswarm.echo-model-recipe/1", "settings": model_settings(),
        "model": "exact-command-model", "inputTemplate": INPUT_TEMPLATE,
        "metadata": model_metadata("{agent}", "{episode}", "{index}", "{retry}")
    })
}

/// Construct the fixed request. The caller validates model/agent/episode/decision/retry
/// bounds before use; this pure function neither admits nor sends a request.
pub fn request(model: &str, agent: u32, episode: u32, decision: u32, retry: u32) -> Value {
    let mut body = model_settings();
    body["model"] = json!(model);
    body["input"] = json!(INPUT_TEMPLATE
        .replace("{agent}", &format!("agent-{}", agent))
        .replace("{episode}", &episode.to_string())
        .replace("{decision}", &decision.to_string()));
    body["metadata"] = model_metadata(
        &format!("agent-{}", agent),
        &episode.to_string(),
        &decision.to_string(),
        &retry.to_string(),
    );
    body
}

/// The exact descriptor emitted by `swarm benchmark --describe`.
pub fn descriptor() -> Value {
    json!({
        "workload": "openswarm-perf-echo-v1", "episodes": EPISODES,
        "decisionsPerEpisode": DECISIONS, "actionsPerDecision": ITEMS,
        "attemptsPerEpisode": ATTEMPTS_PER_EPISODE, "outputTokenLimit": 128,
        "broadcastsPerEpisode": 2, "directMessagesPerEpisode": 2,
        "viewsPerEpisode": DECISIONS, "waitsPerEpisode": DECISIONS,
        "waitLeadMs": WAIT_LEAD_MS, "messageIntervalMs": MESSAGE_INTERVAL_MS,
        "pacingIsInfrastructureLatency": false, "modelRoute": MODEL_ROUTE,
        "orderItemIds": (0..ITEMS).collect::<Vec<_>>(), "waitTopic": "mine",
        "waitSince": "server-current-cursor", "waitTimeoutS": 25,
        "requestTimeoutS": REQUEST_TIMEOUT.as_secs(), "maxReplyBytes": MAX_REPLY,
        "decisionDecoder": benchmark_decision::DECODER,
        "responseProfile": benchmark_decision::ECHO_PROFILE, "modelRecipe": recipe(),
        "maxDecisionBytes": MAX_DECISION,
        "responseDepth": benchmark_decision::RESPONSE_DEPTH,
        "decisionDepth": benchmark_decision::DECISION_DEPTH,
        "requestedServedModel": "exact-command-model",
        "world": "SDK echo", "worldEvent": "task.ping"
    })
}
