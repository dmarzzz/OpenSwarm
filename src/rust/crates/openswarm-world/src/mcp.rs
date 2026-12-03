//! MCP at `/mcp`: streamable HTTP with JSON replies, JSON-RPC 2.0, hand-written. Methods
//! `initialize`, `ping`, `tools/list`, `tools/call`; notifications are accepted (202). No sessions:
//! the agent is the edge's tag on every request. Tools `rules, view, act, say, messages, wait` call
//! the same operations as the `/world/*` routes.

use std::time::Instant;

use bytes::Bytes;
use serde_json::{json, Map, Value};

use crate::{
    agent::{args_of, AgentApi, MAX_ACT},
    core::Reply,
    http::{bytes_out, json_out, Out},
};

/// The protocol versions this server speaks; the newest is offered when the client asks for
/// another.
const VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// The tools and their input schemas.
pub fn tools() -> Value {
    let topics = json!({"type": "array", "items": {"type": "string", "enum": openswarm_proto::TOPICS},
                        "description": "topics to wait on (default mine, messages)"});
    json!([
        {"name": "rules", "description": "The rules, your actions, your budget, the channels and the game's length.",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "view", "description": "Your view of the game now.",
         "inputSchema": {"type": "object", "properties": {
             "since_msg": {"type": "integer", "description": "your message cursor: the view says how many are unread"}}}},
        {"name": "act", "description": "One action: the body {\"a\": \"<action>\", ...} as the rules describe it.",
         "inputSchema": {"type": "object", "properties": {"a": {"type": "string", "description": "the action"}},
                         "required": ["a"], "additionalProperties": true}},
        {"name": "say", "description": "Send a short message (to \"team\", \"public\" or an agent).",
         "inputSchema": {"type": "object", "properties": {"to": {"type": "string"}, "text": {"type": "string"}},
                         "required": ["to", "text"]}},
        {"name": "messages", "description": "A page of your inbox: the messages after `since`, oldest first.",
         "inputSchema": {"type": "object", "properties": {
             "since": {"type": "integer"}, "limit": {"type": "integer"}, "from": {"type": "string"},
             "channel": {"type": "string"}}}},
        {"name": "wait", "description": "Block (at most 25 s) until one of the topics changes after `since`.",
         "inputSchema": {"type": "object", "properties": {
             "topics": topics, "since": {"type": "integer", "description": "an event cursor (default: now)"},
             "since_msg": {"type": "integer"}, "timeout_s": {"type": "number"}}}},
    ])
}

/// Serve one JSON-RPC message from `agent`.
pub async fn handle(
    api: &AgentApi,
    agent: String,
    body: &Bytes,
    received: Instant,
    req: Option<String>,
) -> Out {
    let msg: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return json_out(400, &rpc_error(Value::Null, -32700, "parse error")),
    };
    let Value::Object(msg) = msg else {
        return json_out(
            400,
            &rpc_error(Value::Null, -32600, "one JSON-RPC request object per POST (no batches)"),
        );
    };
    let id = match msg.get("id") {
        None => None,
        Some(v @ (Value::String(_) | Value::Number(_))) => Some(v.clone()),
        Some(_) => {
            return json_out(400, &rpc_error(Value::Null, -32600, "id must be a string or a number"))
        }
    };
    let method = msg.get("method").and_then(Value::as_str);
    if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_none() {
        return json_out(
            400,
            &rpc_error(id.unwrap_or(Value::Null), -32600, "not a JSON-RPC 2.0 request"),
        );
    }
    let Some(id) = id else {
        // a notification (`notifications/initialized`, ...) or a response: nothing to answer
        return bytes_out(202, "application/json", Bytes::new());
    };
    let params = match msg.get("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(p)) => p.clone(),
        Some(_) => return json_out(200, &rpc_error(id, -32602, "params must be an object")),
    };
    let out = match method.unwrap_or_default() {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked.filter(|v| VERSIONS.contains(v)).unwrap_or(VERSIONS[0]);
            rpc_result(
                id,
                json!({"protocolVersion": version, "capabilities": {"tools": {"listChanged": false}},
                       "serverInfo": {"name": "openswarm-world", "version": env!("CARGO_PKG_VERSION")},
                       "instructions": "Call rules first, then view; act, say and wait as the rules describe."}),
            )
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({"tools": tools()})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            let args = match params.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(a)) => a.clone(),
                Some(_) => {
                    return json_out(200, &rpc_error(id, -32602, "arguments must be an object"))
                }
            };
            match call(api, agent, &name, args, received, req).await {
                Some(reply) => rpc_result(id, tool_result(reply)),
                None => rpc_error(
                    id,
                    -32602,
                    &format!("unknown tool {:?}", name.chars().take(40).collect::<String>()),
                ),
            }
        }
        _ => rpc_error(id, -32601, "method not found"),
    };
    json_out(200, &out)
}

async fn call(
    api: &AgentApi,
    agent: String,
    name: &str,
    args: Map<String, Value>,
    received: Instant,
    req: Option<String>,
) -> Option<Reply> {
    let reply = match name {
        "rules" => api.rules(agent).await,
        "view" => api.view(agent, &args_of(&args)).await,
        "act" | "say" => {
            let mut body = args;
            if name == "say" {
                // `a` first, and an `a` argument never overrides the action
                let mut b = Map::new();
                b.insert("a".into(), "say".into());
                b.extend(body.into_iter().filter(|(k, _)| k != "a"));
                body = b;
            }
            let body = Value::Object(body);
            if serde_json::to_vec(&body).map_or(0, |b| b.len()) > MAX_ACT {
                (
                    413,
                    json!({"ok": false, "error": format!("the action is larger than {MAX_ACT} bytes")}),
                )
            } else {
                api.act(agent, body, received, req).await
            }
        }
        "messages" => api.messages(agent, &args_of(&args)).await,
        "wait" => api.wait(agent, &args_of(&args)).await,
        _ => return None,
    };
    Some(reply)
}

fn tool_result((status, v): Reply) -> Value {
    let text = serde_json::to_string(&v).unwrap_or_default();
    let mut r = json!({"content": [{"type": "text", "text": text}], "isError": status != 200});
    if v.is_object() {
        r["structuredContent"] = v;
    }
    r
}
