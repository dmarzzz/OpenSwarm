//! What a request may ask the provider to do. A guest has no network, and the provider must not
//! become one: no hosted tools (web search, remote MCP, code interpreters, file search, computer
//! use), no content by reference (file ids, file or image URLs, stored responses, conversations,
//! prompt templates), nothing that multiplies output past the reservation (`n`, audio). Each route
//! has an allowlist of top-level fields; inside them tools, tool choices, items and content parts
//! are checked by type, and only the client-executed tool types and inline content pass. Anything
//! else is refused (400), never silently dropped (docs/GATEWAY.md, "Request policy").

use serde_json::{Map, Value};

use crate::usage::Api;

/// Why a request was refused: the client-facing message (it may name a field, never a value).
pub type Refused = String;

const RESPONSES_FIELDS: &[&str] = &[
    "model",
    "input",
    "instructions",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "stream",
    "stream_options",
    "max_output_tokens",
    "temperature",
    "top_p",
    "top_logprobs",
    "reasoning",
    "text",
    "include",
    "store",
    "metadata",
    "client_metadata",
    "prompt_cache_key",
    "safety_identifier",
    "user",
    "truncation",
    "service_tier",
];

const CHAT_FIELDS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "n",
    "temperature",
    "top_p",
    "stop",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "top_logprobs",
    "response_format",
    "seed",
    "user",
    "reasoning_effort",
    "verbosity",
    "metadata",
    "store",
    "prompt_cache_key",
    "safety_identifier",
    "service_tier",
];

const MESSAGES_FIELDS: &[&str] = &[
    "model",
    "messages",
    "system",
    "max_tokens",
    "stream",
    "temperature",
    "top_p",
    "top_k",
    "stop_sequences",
    "tools",
    "tool_choice",
    "metadata",
    "thinking",
];

/// `include` values that add nothing fetched or hosted.
const RESPONSES_INCLUDE: &[&str] = &["reasoning.encrypted_content", "message.output_text.logprobs"];

const MAX_DEPTH: usize = 8;

/// The request policy's version, bound into the ledger's policy hash: bump it when what is
/// forwarded changes.
pub const VERSION: u32 = 1;

/// Check a parsed body against the route's policy, and turn provider-side storage off (`store:
/// false`) where the route has it, so nothing a guest sends persists under the operator's key.
pub fn check(api: Api, body: &mut Map<String, Value>) -> Result<(), Refused> {
    let allowed = match api {
        Api::Responses => RESPONSES_FIELDS,
        Api::Chat => CHAT_FIELDS,
        Api::Messages => MESSAGES_FIELDS,
    };
    if let Some(k) = body.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("the field {} is not allowed through the gateway", name(k)));
    }
    match api {
        Api::Responses => responses(body)?,
        Api::Chat => chat(body)?,
        Api::Messages => messages(body)?,
    }
    if api != Api::Messages {
        body.insert("store".into(), Value::Bool(false));
        // Keep the reviewed provider execution profile: a requested service tier becomes `default`.
        if body.contains_key("service_tier") {
            body.insert("service_tier".into(), Value::String("default".into()));
        }
    }
    Ok(())
}

/// A guest-supplied name, safe to echo: short and printable.
fn name(s: &str) -> String {
    let clean: String = s.chars().filter(|c| c.is_ascii_graphic()).take(64).collect();
    format!("`{clean}`")
}

fn kind(v: &Value) -> Option<&str> {
    v.get("type").and_then(Value::as_str)
}

fn array<'a>(v: &'a Value, what: &str) -> Result<&'a Vec<Value>, Refused> {
    v.as_array().ok_or_else(|| format!("{what} must be an array"))
}

fn object<'a>(v: &'a Value, what: &str) -> Result<&'a Map<String, Value>, Refused> {
    v.as_object().ok_or_else(|| format!("{what} must be an object"))
}

fn refuse_type(what: &str, t: Option<&str>) -> Refused {
    match t {
        Some(t) => format!("{what} of type {} is not allowed through the gateway", name(t)),
        None => format!("{what} without a type is not allowed through the gateway"),
    }
}

/// An inline data URL (never a fetch).
fn data_url(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| s.starts_with("data:"))
}

// ---- OpenAI Responses
// -------------------------------------------------------------------------------------------

fn responses(body: &Map<String, Value>) -> Result<(), Refused> {
    if let Some(t) = body.get("tools") {
        responses_tools(t)?;
    }
    if let Some(c) = body.get("tool_choice") {
        responses_tool_choice(c)?;
    }
    if let Some(inc) = body.get("include") {
        for v in array(inc, "include")? {
            if !v.as_str().is_some_and(|s| RESPONSES_INCLUDE.contains(&s)) {
                return Err("an include value is not allowed through the gateway".into());
            }
        }
    }
    match body.get("input") {
        None | Some(Value::String(_)) => {}
        Some(Value::Array(items)) => {
            for it in items {
                responses_item(it)?;
            }
        }
        Some(_) => return Err("input must be a string or an array".into()),
    }
    Ok(())
}

/// Client-executed tools only: `function` and `custom` (free-form input, e.g. nanocodex's `exec`).
fn responses_tools(v: &Value) -> Result<(), Refused> {
    for t in array(v, "tools")? {
        match kind(t) {
            Some("function" | "custom") => {}
            other => return Err(refuse_type("a tool", other)),
        }
    }
    Ok(())
}

fn responses_tool_choice(v: &Value) -> Result<(), Refused> {
    match v {
        Value::String(s) if matches!(s.as_str(), "auto" | "none" | "required") => Ok(()),
        Value::Object(_) => match kind(v) {
            Some("function" | "custom") => Ok(()),
            Some("allowed_tools") => responses_tools(v.get("tools").unwrap_or(&Value::Null)),
            other => Err(refuse_type("a tool_choice", other)),
        },
        _ => Err("tool_choice is not allowed through the gateway".into()),
    }
}

fn responses_item(it: &Value) -> Result<(), Refused> {
    object(it, "an input item")?;
    // An item with a role and no type is a message (the "easy" input form).
    let t = kind(it).or_else(|| it.get("role").map(|_| "message"));
    match t {
        Some("message") => match it.get("content") {
            None | Some(Value::String(_)) => Ok(()),
            Some(c) => responses_parts(c, 0),
        },
        Some("function_call" | "custom_tool_call" | "reasoning") => Ok(()),
        Some("function_call_output" | "custom_tool_call_output") => match it.get("output") {
            None | Some(Value::String(_)) => Ok(()),
            Some(o) => responses_parts(o, 0),
        },
        // Tools a client adds mid-conversation (nanocodex lists its tools here).
        Some("additional_tools") => {
            responses_tools(it.get("tools").unwrap_or(&Value::Array(Vec::new())))
        }
        other => Err(refuse_type("an input item", other)),
    }
}

fn responses_parts(v: &Value, depth: usize) -> Result<(), Refused> {
    if depth > MAX_DEPTH {
        return Err("content is nested too deeply".into());
    }
    for p in array(v, "content")? {
        object(p, "a content part")?;
        match kind(p) {
            Some(
                "input_text" | "output_text" | "text" | "refusal" | "summary_text" |
                "reasoning_text",
            ) => {}
            Some("input_image") if p.get("file_id").is_none() && data_url(p.get("image_url")) => {}
            Some("input_file")
                if p.get("file_id").is_none() &&
                    p.get("file_url").is_none() &&
                    p.get("file_data").is_some() => {}
            Some("input_image" | "input_file") => {
                return Err(
                    "content by reference (a file id or URL) is not allowed; send it inline".into(),
                );
            }
            other => return Err(refuse_type("a content part", other)),
        }
    }
    Ok(())
}

// ---- OpenAI Chat Completions
// ------------------------------------------------------------------------------------

fn chat(body: &Map<String, Value>) -> Result<(), Refused> {
    match body.get("n") {
        None | Some(Value::Null) => {}
        Some(n) if n.as_u64() == Some(1) => {}
        Some(_) => return Err("n must be 1".into()),
    }
    if let Some(t) = body.get("tools") {
        chat_tools(t)?;
    }
    if let Some(c) = body.get("tool_choice") {
        match c {
            Value::String(s) if matches!(s.as_str(), "auto" | "none" | "required") => {}
            Value::Object(_) => match kind(c) {
                Some("function" | "custom") => {}
                Some("allowed_tools") => {
                    let tools =
                        c.get("allowed_tools").and_then(|a| a.get("tools")).unwrap_or(&Value::Null);
                    chat_tools(tools)?;
                }
                other => return Err(refuse_type("a tool_choice", other)),
            },
            _ => return Err("tool_choice is not allowed through the gateway".into()),
        }
    }
    let Some(msgs) = body.get("messages") else { return Ok(()) };
    for m in array(msgs, "messages")? {
        object(m, "a message")?;
        match m.get("role").and_then(Value::as_str) {
            Some("system" | "developer" | "user" | "assistant" | "tool") => {}
            other => return Err(refuse_type("a message role", other)),
        }
        match m.get("content") {
            None | Some(Value::Null | Value::String(_)) => {}
            Some(c) => chat_parts(c)?,
        }
    }
    Ok(())
}

fn chat_tools(v: &Value) -> Result<(), Refused> {
    for t in array(v, "tools")? {
        match kind(t) {
            Some("function" | "custom") => {}
            other => return Err(refuse_type("a tool", other)),
        }
    }
    Ok(())
}

fn chat_parts(v: &Value) -> Result<(), Refused> {
    for p in array(v, "content")? {
        object(p, "a content part")?;
        match kind(p) {
            Some("text" | "refusal" | "input_audio") => {}
            Some("image_url") if data_url(p.get("image_url").and_then(|i| i.get("url"))) => {}
            Some("file")
                if p.get("file").is_some_and(|f| {
                    f.get("file_id").is_none() && f.get("file_data").is_some()
                }) => {}
            Some("image_url" | "file") => {
                return Err(
                    "content by reference (a file id or URL) is not allowed; send it inline".into(),
                );
            }
            other => return Err(refuse_type("a content part", other)),
        }
    }
    Ok(())
}

// ---- Anthropic Messages
// -----------------------------------------------------------------------------------------

fn messages(body: &Map<String, Value>) -> Result<(), Refused> {
    if let Some(t) = body.get("tools") {
        for tool in array(t, "tools")? {
            object(tool, "a tool")?;
            // Client tools only (a name and an input schema); every typed tool is a server or
            // versioned tool.
            match kind(tool) {
                None | Some("custom") => {}
                other => return Err(refuse_type("a tool", other)),
            }
        }
    }
    if let Some(c) = body.get("tool_choice") {
        object(c, "tool_choice")?;
        match kind(c) {
            Some("auto" | "any" | "tool" | "none") => {}
            other => return Err(refuse_type("a tool_choice", other)),
        }
    }
    match body.get("system") {
        None | Some(Value::String(_)) => {}
        Some(s) => anthropic_blocks(s, 0)?,
    }
    let Some(msgs) = body.get("messages") else { return Ok(()) };
    for m in array(msgs, "messages")? {
        object(m, "a message")?;
        match m.get("role").and_then(Value::as_str) {
            Some("user" | "assistant") => {}
            other => return Err(refuse_type("a message role", other)),
        }
        match m.get("content") {
            None | Some(Value::String(_)) => {}
            Some(c) => anthropic_blocks(c, 0)?,
        }
    }
    Ok(())
}

fn anthropic_blocks(v: &Value, depth: usize) -> Result<(), Refused> {
    if depth > MAX_DEPTH {
        return Err("content is nested too deeply".into());
    }
    for b in array(v, "content")? {
        object(b, "a content block")?;
        match kind(b) {
            Some("text" | "tool_use" | "thinking" | "redacted_thinking") => {}
            Some("image" | "document") => match b.get("source").and_then(kind) {
                Some("base64" | "text") => {}
                Some("content") => {
                    anthropic_blocks(b["source"].get("content").unwrap_or(&Value::Null), depth + 1)?
                }
                _ => {
                    return Err(
                        "content by reference (a file id or URL) is not allowed; send it inline"
                            .into(),
                    )
                }
            },
            Some("tool_result") => match b.get("content") {
                None | Some(Value::String(_)) => {}
                Some(c) => anthropic_blocks(c, depth + 1)?,
            },
            other => return Err(refuse_type("a content block", other)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(api: Api, v: Value) -> Result<Map<String, Value>, Refused> {
        let mut m = v.as_object().unwrap().clone();
        check(api, &mut m).map(|()| m)
    }

    #[test]
    fn a_nanocodex_request_passes_and_storage_is_off() {
        let r = run(
            Api::Responses,
            json!({"model": "m", "stream": true, "store": true, "tool_choice": "auto", "parallel_tool_calls": false,
            "reasoning": {"effort": "low"}, "include": ["reasoning.encrypted_content"], "text": {"verbosity": "low"},
            "prompt_cache_key": "k", "client_metadata": {"session_id": "s"},
            "input": [
                {"type": "additional_tools", "id": "at", "role": "developer",
                 "tools": [{"type": "custom", "name": "exec"}, {"type": "function", "name": "wait"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
                {"type": "custom_tool_call", "call_id": "c", "name": "exec", "input": "x"},
                {"type": "custom_tool_call_output", "call_id": "c", "output": "ok"},
                {"role": "user", "content": "plain"},
                {"type": "message", "role": "user", "content": [
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                    {"type": "input_file", "filename": "a.txt", "file_data": "data:text/plain;base64,AAAA"}]}
            ]}),
        )
        .unwrap();
        assert_eq!(r["store"], false);
    }

    #[test]
    fn a_requested_service_tier_is_billed_at_the_default_rate() {
        for api in [Api::Responses, Api::Chat] {
            let b = run(api, json!({"model": "m", "service_tier": "priority"})).unwrap();
            assert_eq!(b["service_tier"], "default");
        }
        let b = run(Api::Responses, json!({"model": "m"})).unwrap();
        assert!(!b.contains_key("service_tier"));
    }

    #[test]
    fn hosted_tools_and_references_are_refused() {
        let cases = [
            (Api::Responses, json!({"model": "m", "tools": [{"type": "web_search"}]})),
            (
                Api::Responses,
                json!({"model": "m", "tools": [{"type": "mcp", "server_url": "https://x"}]}),
            ),
            (Api::Responses, json!({"model": "m", "tools": [{"type": "code_interpreter"}]})),
            (Api::Responses, json!({"model": "m", "tool_choice": {"type": "web_search_preview"}})),
            (
                Api::Responses,
                json!({"model": "m", "input": [{"type": "additional_tools", "tools": [{"type": "file_search"}]}]}),
            ),
            (Api::Responses, json!({"model": "m", "previous_response_id": "resp_1"})),
            (Api::Responses, json!({"model": "m", "conversation": "conv_1"})),
            (Api::Responses, json!({"model": "m", "prompt": {"id": "pmpt_1"}})),
            (Api::Responses, json!({"model": "m", "background": true})),
            (Api::Responses, json!({"model": "m", "include": ["web_search_call.action.sources"]})),
            (
                Api::Responses,
                json!({"model": "m", "input": [{"type": "item_reference", "id": "msg_1"}]}),
            ),
            (
                Api::Responses,
                json!({"model": "m", "input": [{"type": "web_search_call", "id": "ws_1"}]}),
            ),
            (
                Api::Responses,
                json!({"model": "m", "input": [{"role": "user", "content": [
                {"type": "input_image", "image_url": "https://evil.example/a.png"}]}]}),
            ),
            (
                Api::Responses,
                json!({"model": "m", "input": [{"role": "user", "content": [
                {"type": "input_file", "file_url": "https://evil.example/big.pdf"}]}]}),
            ),
            (
                Api::Responses,
                json!({"model": "m", "input": [{"role": "user", "content": [
                {"type": "input_file", "file_id": "file-1"}]}]}),
            ),
            (
                Api::Responses,
                json!({"model": "m", "input": [{"type": "function_call_output", "call_id": "c",
                "output": [{"type": "input_image", "image_url": "http://evil.example/x"}]}]}),
            ),
            (Api::Chat, json!({"model": "m", "web_search_options": {}})),
            (Api::Chat, json!({"model": "m", "n": 8})),
            (Api::Chat, json!({"model": "m", "audio": {"voice": "x"}})),
            (Api::Chat, json!({"model": "m", "tools": [{"type": "web_search"}]})),
            (
                Api::Chat,
                json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "https://evil.example/a.png"}}]}]}),
            ),
            (
                Api::Chat,
                json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "file", "file": {"file_id": "file-1"}}]}]}),
            ),
            (
                Api::Messages,
                json!({"model": "m", "mcp_servers": [{"type": "url", "url": "https://x"}]}),
            ),
            (Api::Messages, json!({"model": "m", "container": "c"})),
            (
                Api::Messages,
                json!({"model": "m", "tools": [{"type": "web_search_20250305", "name": "web_search"}]}),
            ),
            (
                Api::Messages,
                json!({"model": "m", "tools": [{"type": "web_fetch_20250910", "name": "web_fetch"}]}),
            ),
            (
                Api::Messages,
                json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "url", "url": "https://evil.example/a.png"}}]}]}),
            ),
            (
                Api::Messages,
                json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "file", "file_id": "file_1"}}]}]}),
            ),
            (
                Api::Messages,
                json!({"model": "m", "messages": [{"role": "user", "content": [{"type": "tool_result",
                "tool_use_id": "t", "content": [{"type": "image", "source": {"type": "url", "url": "https://x"}}]}]}]}),
            ),
            (
                Api::Messages,
                json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "container_upload", "file_id": "file_1"}]}]}),
            ),
        ];
        for (api, body) in cases {
            assert!(run(api, body.clone()).is_err(), "{api:?} {body}");
        }
        assert_eq!(
            run(Api::Responses, json!({"model": "m", "tools": [{"type": "web_search"}]}))
                .unwrap_err(),
            "a tool of type `web_search` is not allowed through the gateway"
        );
        assert_eq!(
            run(Api::Responses, json!({"model": "m", "previous_response_id": "r"})).unwrap_err(),
            "the field `previous_response_id` is not allowed through the gateway"
        );
    }

    #[test]
    fn client_tools_and_inline_content_pass() {
        run(
            Api::Chat,
            json!({"model": "m", "n": 1, "tools": [{"type": "function", "function": {"name": "bash"}}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA"}}]},
                {"role": "tool", "tool_call_id": "c", "content": "ok"}]}),
        )
        .unwrap();
        let m = run(
            Api::Messages,
            json!({"model": "m", "system": [{"type": "text", "text": "s"}],
            "tools": [{"name": "bash", "input_schema": {"type": "object"}}], "tool_choice": {"type": "auto"},
            "messages": [{"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t",
                "content": [{"type": "text", "text": "ok"}]},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA"}}]}]}),
        )
        .unwrap();
        assert!(!m.contains_key("store"));
    }
}
