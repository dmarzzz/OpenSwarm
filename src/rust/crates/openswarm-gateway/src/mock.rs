//! The mock model: deterministic scripted replies, in each wire format, streamed or not, that make
//! a coding agent run shell commands. The step is the number of tool results already in the
//! request, so the mock keeps no state: step 0 asks for `swarm view`, step 1 plays the `stubMove`
//! it finds in the last tool result, then the final text ends the loop. Each call goes to a tool
//! the request advertises: the first of the script's tools whose type and name match one the client
//! offered (nanocodex's custom `exec`, a `bash` or `shell` function, ...), in that tool's wire
//! shape. The script is a small JSON file (docs/GATEWAY.md).

use anyhow::{bail, Context};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::usage::{Api, Usage};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// Text the assistant says alongside the tool call (none when empty).
    #[serde(default)]
    pub text: String,
    /// The shell command; `{stubMove}` is replaced by the compact JSON of the last view's
    /// `stubMove`, quoted for a single-quoted shell string.
    pub command: String,
}

/// The two shapes of a client-executed tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolKind {
    /// JSON arguments (`function` in OpenAI's formats; every Anthropic client tool).
    Function,
    /// Free-form text input (OpenAI `custom` tools, e.g. nanocodex's `exec`).
    Custom,
}

/// How to call one tool a client may offer.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptTool {
    #[serde(rename = "type")]
    pub kind: ToolKind,
    pub name: String,
    /// A function tool's arguments: every string has `{command}` replaced by the command.
    #[serde(default)]
    pub arguments: Option<Value>,
    /// A custom tool's input: `{command}` is replaced by the command, `{command_json}` by it as a
    /// JSON string.
    #[serde(default)]
    pub input: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    /// The tools the mock knows how to call, in order of preference.
    #[serde(default = "default_tools")]
    pub tools: Vec<ScriptTool>,
    pub steps: Vec<Step>,
    /// The text of the reply after the last step (no tool call).
    pub final_text: String,
    /// Fixed synthetic usage; absent: input = request bytes / 4, output = reply bytes / 4.
    #[serde(default)]
    pub usage: Option<FixedUsage>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixedUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

fn default_tools() -> Vec<ScriptTool> {
    let function = |name: &str, arguments: Value| ScriptTool {
        kind: ToolKind::Function,
        name: name.into(),
        arguments: Some(arguments),
        input: None,
    };
    vec![
        // nanocodex: JavaScript that calls its nested exec_command tool.
        ScriptTool {
            kind: ToolKind::Custom,
            name: "exec".into(),
            arguments: None,
            input: Some(
                "const r = await tools.exec_command({cmd: {command_json}});\ntext(r.output);"
                    .into(),
            ),
        },
        function("exec_command", json!({"cmd": "{command}"})),
        function("bash", json!({"command": "{command}"})),
        function("shell", json!({"command": ["bash", "-lc", "{command}"]})),
    ]
}

impl Default for Script {
    fn default() -> Self {
        Script {
            tools: default_tools(),
            steps: vec![
                Step { text: "First, look at the world.".into(), command: "swarm view".into() },
                Step {
                    text: "Now play the suggested move.".into(),
                    command: "swarm act '{stubMove}'".into(),
                },
            ],
            final_text: "I looked at the world and played my move.".into(),
            usage: None,
        }
    }
}

impl Script {
    pub fn from_json(text: &str) -> anyhow::Result<Script> {
        let s: Script = serde_json::from_str(text).context("mock script")?;
        for t in &s.tools {
            match (t.kind, &t.arguments, &t.input) {
                (ToolKind::Function, Some(a), None) if a.is_object() => {}
                (ToolKind::Custom, None, Some(_)) => {}
                (ToolKind::Function, ..) => {
                    bail!("mock script: function tool {:?} needs an arguments object", t.name)
                }
                (ToolKind::Custom, ..) => {
                    bail!("mock script: custom tool {:?} needs an input string", t.name)
                }
            }
        }
        Ok(s)
    }
}

/// A tool call, ready to render.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Function { name: String, arguments: Value },
    Custom { name: String, input: String },
}

/// What the mock says this turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Turn {
    Call { text: String, call: Call },
    Final { text: String },
}

/// Choose the turn for a request.
pub fn turn(script: &Script, api: Api, body: &Map<String, Value>) -> Turn {
    let outputs = tool_outputs(api, body);
    let Some(step) = script.steps.get(outputs.len()) else {
        return Turn::Final { text: script.final_text.clone() };
    };
    let offered = offered_tools(api, body);
    let Some(tool) =
        script.tools.iter().find(|t| offered.iter().any(|(k, n)| *k == t.kind && *n == t.name))
    else {
        return Turn::Final {
            text: "No tool I know how to call is offered; nothing to run.".into(),
        };
    };
    let command = if step.command.contains("{stubMove}") {
        match outputs.last().and_then(|o| stub_move(o)) {
            Some(m) => step.command.replace("{stubMove}", &m.replace('\'', r"'\''")),
            None => {
                return Turn::Final {
                    text: "There is no stubMove in the view; nothing to play.".into(),
                }
            }
        }
    } else {
        step.command.clone()
    };
    let call = match tool.kind {
        ToolKind::Function => Call::Function {
            name: tool.name.clone(),
            arguments: fill(tool.arguments.as_ref().unwrap_or(&Value::Null), &command),
        },
        ToolKind::Custom => Call::Custom {
            name: tool.name.clone(),
            input: tool
                .input
                .as_deref()
                .unwrap_or("{command}")
                .replace("{command_json}", &Value::String(command.clone()).to_string())
                .replace("{command}", &command),
        },
    };
    Turn::Call { text: step.text.clone(), call }
}

/// The (kind, name) of every tool the request offers.
fn offered_tools(api: Api, body: &Map<String, Value>) -> Vec<(ToolKind, String)> {
    let mut lists: Vec<&Value> = body.get("tools").into_iter().collect();
    if api == Api::Responses &&
        let Some(items) = body.get("input").and_then(Value::as_array)
    {
        lists.extend(
            items
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) == Some("additional_tools"))
                .filter_map(|i| i.get("tools")),
        );
    }
    let s = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    lists
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|t| {
            let ty = t.get("type").and_then(Value::as_str);
            match (api, ty) {
                (Api::Messages, None | Some("custom")) => {
                    Some((ToolKind::Function, s(t.get("name"))?))
                }
                (Api::Messages, _) => None,
                (Api::Responses, Some("function")) => Some((ToolKind::Function, s(t.get("name"))?)),
                (Api::Responses, Some("custom")) => Some((ToolKind::Custom, s(t.get("name"))?)),
                (Api::Chat, Some("function")) => {
                    Some((ToolKind::Function, s(t.get("function").and_then(|f| f.get("name")))?))
                }
                (Api::Chat, Some("custom")) => {
                    Some((ToolKind::Custom, s(t.get("custom").and_then(|f| f.get("name")))?))
                }
                _ => None,
            }
        })
        .collect()
}

fn fill(v: &Value, command: &str) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace("{command}", command)),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill(x, command)).collect()),
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), fill(x, command))).collect())
        }
        other => other.clone(),
    }
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(text_of).collect::<Vec<_>>().join(""),
        Value::Object(o) => {
            o.get("text").or_else(|| o.get("output")).map(text_of).unwrap_or_default()
        }
        _ => String::new(),
    }
}

/// The tool results in the request, oldest first.
fn tool_outputs(api: Api, body: &Map<String, Value>) -> Vec<String> {
    let items = |k: &str| body.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    match api {
        Api::Responses => items("input")
            .iter()
            .filter(|i| {
                i.get("type").and_then(Value::as_str).is_some_and(|t| t.ends_with("_call_output"))
            })
            .map(|i| i.get("output").map(text_of).unwrap_or_default())
            .collect(),
        Api::Chat => items("messages")
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
            .map(|m| m.get("content").map(text_of).unwrap_or_default())
            .collect(),
        Api::Messages => items("messages")
            .iter()
            .filter_map(|m| m.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            .map(|b| b.get("content").map(text_of).unwrap_or_default())
            .collect(),
    }
}

fn find_key<'a>(v: &'a Value, key: &str, depth: u8) -> Option<&'a Value> {
    if depth == 0 {
        return None;
    }
    match v {
        Value::Object(o) => {
            o.get(key).or_else(|| o.values().find_map(|x| find_key(x, key, depth - 1)))
        }
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key, depth - 1)),
        _ => None,
    }
}

/// The compact JSON of the first non-null `stubMove` in a tool result (plain JSON, JSON inside a
/// wrapper's `output` string, or JSON after other text).
fn stub_move(text: &str) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if let Some(m) = find_key(&v, "stubMove", 8).filter(|m| !m.is_null()) {
            return Some(m.to_string());
        }
        if let Some(inner) = v.get("output").and_then(Value::as_str) {
            return stub_move(inner);
        }
    }
    let at = text.find("\"stubMove\"")?;
    let rest = text[at + "\"stubMove\"".len()..].trim_start().strip_prefix(':')?;
    let m: Value = serde_json::Deserializer::from_str(rest).into_iter::<Value>().next()?.ok()?;
    (!m.is_null()).then(|| m.to_string())
}

/// A rendered reply.
pub struct Reply {
    pub content_type: &'static str,
    pub body: Bytes,
    pub usage: Usage,
}

/// Render a turn in the route's format. `id` makes the reply's ids (the edge's request id).
pub fn render(
    script: &Script,
    api: Api,
    stream: bool,
    model: &str,
    id: &str,
    request_bytes: usize,
    t: &Turn,
) -> Reply {
    let (text, call) = match t {
        Turn::Call { text, call } => (text.as_str(), Some(call)),
        Turn::Final { text } => (text.as_str(), None),
    };
    let call_len = match call {
        Some(Call::Function { arguments, .. }) => arguments.to_string().len(),
        Some(Call::Custom { input, .. }) => input.len(),
        None => 0,
    };
    let usage = match script.usage {
        Some(u) => Usage { input: u.input_tokens, output: u.output_tokens, cached: 0 },
        None => Usage {
            input: (request_bytes as u64).div_ceil(4),
            output: ((text.len() + call_len) as u64).div_ceil(4).max(1),
            cached: 0,
        },
    };
    let body = match api {
        Api::Responses => responses(stream, model, id, text, call, usage),
        Api::Chat => chat(stream, model, id, text, call, usage),
        Api::Messages => messages(stream, model, id, text, call, usage),
    };
    Reply {
        content_type: if stream { "text/event-stream" } else { "application/json" },
        body: body.into(),
        usage,
    }
}

fn sse(out: &mut String, event: Option<&str>, data: &Value) {
    if let Some(e) = event {
        out.push_str("event: ");
        out.push_str(e);
        out.push('\n');
    }
    out.push_str("data: ");
    out.push_str(&data.to_string());
    out.push_str("\n\n");
}

fn responses(
    stream: bool,
    model: &str,
    id: &str,
    text: &str,
    call: Option<&Call>,
    u: Usage,
) -> String {
    let mut output = Vec::new();
    if !text.is_empty() || call.is_none() {
        output.push(json!({"type": "message", "id": format!("msg_mock_{id}"), "status": "completed",
            "role": "assistant", "content": [{"type": "output_text", "text": text, "annotations": []}]}));
    }
    match call {
        Some(Call::Function { name, arguments }) => output.push(json!({"type": "function_call",
            "id": format!("fc_mock_{id}"), "call_id": format!("call_mock_{id}"), "name": name,
            "arguments": arguments.to_string(), "status": "completed"})),
        Some(Call::Custom { name, input }) => output.push(json!({"type": "custom_tool_call",
            "id": format!("ctc_mock_{id}"), "call_id": format!("call_mock_{id}"), "name": name, "input": input,
            "status": "completed"})),
        None => {}
    }
    let usage = json!({"input_tokens": u.input, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": u.output,
        "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": u.input + u.output});
    let response = |status: &str, output: Value, usage: Value| {
        json!({"id": format!("resp_mock_{id}"), "object": "response", "created_at": 0, "status": status, "model": model,
            "output": output, "usage": usage})
    };
    if !stream {
        return response("completed", Value::Array(output), usage).to_string();
    }
    let mut out = String::new();
    let mut seq = 0u64;
    let mut ev = |out: &mut String, kind: &str, mut data: Value| {
        data["type"] = kind.into();
        data["sequence_number"] = seq.into();
        seq += 1;
        sse(out, Some(kind), &data);
    };
    ev(
        &mut out,
        "response.created",
        json!({"response": response("in_progress", json!([]), Value::Null)}),
    );
    for (i, item) in output.iter().enumerate() {
        let item_id = item["id"].clone();
        let mut added = item.clone();
        added["status"] = "in_progress".into();
        // (field emptied in `added`, delta event, done event, the field the done event carries)
        let (field, delta, done, done_field) = match item["type"].as_str() {
            Some("message") => {
                added["content"] = json!([]);
                ("text", "response.output_text.delta", "response.output_text.done", "text")
            }
            Some("function_call") => (
                "arguments",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
                "arguments",
            ),
            _ => (
                "input",
                "response.custom_tool_call_input.delta",
                "response.custom_tool_call_input.done",
                "input",
            ),
        };
        let value = if item["type"] == "message" { Value::from(text) } else { item[field].clone() };
        if item["type"] != "message" {
            added[field] = "".into();
        }
        ev(&mut out, "response.output_item.added", json!({"output_index": i, "item": added}));
        let mut d = json!({"item_id": item_id, "output_index": i, "delta": value});
        let mut f = json!({"item_id": item_id, "output_index": i});
        f[done_field] = value.clone();
        if item["type"] == "message" {
            d["content_index"] = 0.into();
            f["content_index"] = 0.into();
        }
        ev(&mut out, delta, d);
        ev(&mut out, done, f);
        ev(&mut out, "response.output_item.done", json!({"output_index": i, "item": item}));
    }
    ev(
        &mut out,
        "response.completed",
        json!({"response": response("completed", Value::Array(output), usage)}),
    );
    out
}

fn chat(stream: bool, model: &str, id: &str, text: &str, call: Option<&Call>, u: Usage) -> String {
    let call = call.map(|c| match c {
        Call::Function { name, arguments } => json!({"id": format!("call_mock_{id}"), "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()}}),
        Call::Custom { name, input } => {
            json!({"id": format!("call_mock_{id}"), "type": "custom", "custom": {"name": name, "input": input}})
        }
    });
    let finish = if call.is_some() { "tool_calls" } else { "stop" };
    let usage = json!({"prompt_tokens": u.input, "completion_tokens": u.output, "total_tokens": u.input + u.output});
    let cid = format!("chatcmpl-mock-{id}");
    if !stream {
        let mut message = json!({"role": "assistant", "content": text});
        if let Some(c) = &call {
            message["tool_calls"] = json!([c]);
        }
        return json!({"id": cid, "object": "chat.completion", "created": 0, "model": model,
            "choices": [{"index": 0, "message": message, "finish_reason": finish}], "usage": usage})
        .to_string();
    }
    let chunk = |choices: Value, usage: Value| json!({"id": cid, "object": "chat.completion.chunk", "created": 0, "model": model, "choices": choices, "usage": usage});
    let mut out = String::new();
    sse(
        &mut out,
        None,
        &chunk(
            json!([{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]),
            Value::Null,
        ),
    );
    if let Some(mut c) = call {
        c["index"] = 0.into();
        sse(
            &mut out,
            None,
            &chunk(
                json!([{"index": 0, "delta": {"tool_calls": [c]}, "finish_reason": null}]),
                Value::Null,
            ),
        );
    }
    sse(
        &mut out,
        None,
        &chunk(json!([{"index": 0, "delta": {}, "finish_reason": finish}]), Value::Null),
    );
    sse(&mut out, None, &chunk(json!([]), usage));
    out.push_str("data: [DONE]\n\n");
    out
}

fn messages(
    stream: bool,
    model: &str,
    id: &str,
    text: &str,
    call: Option<&Call>,
    u: Usage,
) -> String {
    // Anthropic has no free-form tools: a custom call is never chosen for this route, but would
    // render as JSON input.
    let call = call.map(|c| match c {
        Call::Function { name, arguments } => (name.as_str(), arguments.clone()),
        Call::Custom { name, input } => (name.as_str(), json!({"input": input})),
    });
    let mut content = Vec::new();
    if !text.is_empty() || call.is_none() {
        content.push(json!({"type": "text", "text": text}));
    }
    if let Some((name, input)) = &call {
        content.push(json!({"type": "tool_use", "id": format!("toolu_mock_{id}"), "name": name, "input": input}));
    }
    let stop = if call.is_some() { "tool_use" } else { "end_turn" };
    let message = |content: Value, stop: Value, usage: Value| {
        json!({"id": format!("msg_mock_{id}"), "type": "message", "role": "assistant", "model": model, "content": content,
            "stop_reason": stop, "stop_sequence": null, "usage": usage})
    };
    if !stream {
        return message(
            Value::Array(content),
            stop.into(),
            json!({"input_tokens": u.input, "output_tokens": u.output}),
        )
        .to_string();
    }
    let mut out = String::new();
    let ev = |out: &mut String, kind: &str, mut data: Value| {
        data["type"] = kind.into();
        sse(out, Some(kind), &data);
    };
    ev(
        &mut out,
        "message_start",
        json!({"message": message(json!([]), Value::Null, json!({"input_tokens": u.input, "output_tokens": 1}))}),
    );
    for (i, block) in content.iter().enumerate() {
        if block["type"] == "text" {
            ev(
                &mut out,
                "content_block_start",
                json!({"index": i, "content_block": {"type": "text", "text": ""}}),
            );
            ev(
                &mut out,
                "content_block_delta",
                json!({"index": i, "delta": {"type": "text_delta", "text": text}}),
            );
        } else {
            let mut start = block.clone();
            start["input"] = json!({});
            ev(&mut out, "content_block_start", json!({"index": i, "content_block": start}));
            ev(
                &mut out,
                "content_block_delta",
                json!({"index": i, "delta": {"type": "input_json_delta", "partial_json": block["input"].to_string()}}),
            );
        }
        ev(&mut out, "content_block_stop", json!({"index": i}));
    }
    ev(
        &mut out,
        "message_delta",
        json!({"delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": u.output}}),
    );
    ev(&mut out, "message_stop", json!({}));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Scanner;

    fn body(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn command(t: Turn) -> Option<String> {
        match t {
            Turn::Call { call: Call::Function { arguments, .. }, .. } => {
                Some(arguments["command"].as_str().unwrap().to_string())
            }
            _ => None,
        }
    }

    #[test]
    fn steps_follow_tool_results() {
        let s = Script::default();
        let bash = json!([{"type": "function", "name": "bash"}]);
        assert_eq!(
            command(turn(&s, Api::Responses, &body(json!({"input": "hi", "tools": bash}))))
                .unwrap(),
            "swarm view"
        );
        let view = r#"{"t": 3, "stubMove": {"op": "bid", "note": "it's"}}"#;
        let r = body(
            json!({"tools": bash, "input": [{"type": "function_call_output", "call_id": "c", "output": view}]}),
        );
        assert_eq!(
            command(turn(&s, Api::Responses, &r)).unwrap(),
            r#"swarm act '{"op":"bid","note":"it'\''s"}'"#
        );
        // codex wraps tool output as {"output": "...", "metadata": ...}; chat carries it as a tool
        // message.
        let wrapped =
            json!({"output": format!("ran ok\n{view}"), "metadata": {"exit_code": 0}}).to_string();
        let c = body(json!({"tools": [{"type": "function", "function": {"name": "bash"}}],
            "messages": [{"role": "user", "content": "go"}, {"role": "tool", "content": wrapped}]}));
        assert_eq!(
            command(turn(&s, Api::Chat, &c)).unwrap(),
            r#"swarm act '{"op":"bid","note":"it'\''s"}'"#
        );
        let m = body(json!({"tools": [{"name": "bash", "input_schema": {}}], "messages": [
            {"role": "user", "content": [{"type": "tool_result", "content": [{"type": "text", "text": view}]}]},
            {"role": "user", "content": [{"type": "tool_result", "content": "ok"}]}]}));
        assert_eq!(turn(&s, Api::Messages, &m), Turn::Final { text: s.final_text.clone() });
        let none = body(json!({"tools": [{"type": "function", "function": {"name": "bash"}}],
            "messages": [{"role": "tool", "content": "{\"stubMove\": null}"}]}));
        assert!(matches!(turn(&s, Api::Chat, &none), Turn::Final { .. }));
    }

    #[test]
    fn the_call_goes_to_an_offered_tool_in_its_shape() {
        let s = Script::default();
        // nanocodex lists its tools in an `additional_tools` input item: a custom `exec` that takes
        // JavaScript.
        let nc = body(json!({"input": [
            {"type": "additional_tools", "tools": [{"type": "function", "name": "wait"}, {"type": "custom", "name": "exec"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}]}));
        let Turn::Call { call: Call::Custom { name, input }, .. } = turn(&s, Api::Responses, &nc)
        else {
            panic!()
        };
        assert_eq!(name, "exec");
        assert_eq!(
            input,
            "const r = await tools.exec_command({cmd: \"swarm view\"});\ntext(r.output);"
        );
        // codex's shell function takes an argv.
        let codex = body(json!({"tools": [{"type": "function", "name": "shell"}], "input": "go"}));
        let Turn::Call { call: Call::Function { name, arguments }, .. } =
            turn(&s, Api::Responses, &codex)
        else {
            panic!()
        };
        assert_eq!(
            (name.as_str(), arguments),
            ("shell", json!({"command": ["bash", "-lc", "swarm view"]}))
        );
        // Same name, wrong kind, or nothing offered: no call.
        for b in [json!({"tools": [{"type": "function", "name": "exec"}]}), json!({"input": "go"})]
        {
            assert!(matches!(turn(&s, Api::Responses, &body(b)), Turn::Final { .. }));
        }
        assert!(Script::from_json(
            r#"{"tools":[{"type":"custom","name":"x"}],"steps":[],"final_text":""}"#
        )
        .is_err());
    }

    #[test]
    fn rendered_replies_carry_their_usage() {
        let s = Script::default();
        let calls = [
            Call::Function { name: "bash".into(), arguments: json!({"command": "swarm view"}) },
            Call::Custom { name: "exec".into(), input: "run(\"swarm view\")".into() },
        ];
        for call in calls {
            let t = Turn::Call { text: "look".into(), call: call.clone() };
            for api in [Api::Responses, Api::Chat, Api::Messages] {
                for stream in [false, true] {
                    let r = render(&s, api, stream, "m", "r1", 400, &t);
                    let mut sc = Scanner::new(api, stream);
                    sc.feed(&r.body);
                    assert_eq!(sc.finish(), Some(r.usage), "{api:?} stream={stream}");
                    assert_eq!(r.usage.input, 100);
                    let text = String::from_utf8(r.body.to_vec()).unwrap();
                    assert!(text.contains("swarm view"), "{api:?} stream={stream}");
                    if matches!(call, Call::Custom { .. }) && api == Api::Responses {
                        assert!(text.contains("custom_tool_call"), "{text}");
                    }
                }
            }
        }
    }
}
