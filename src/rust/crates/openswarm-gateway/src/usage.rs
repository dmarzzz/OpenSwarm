//! The three wire formats, as far as the gateway reads them: the request's `model`, `stream` and
//! output bound, and the reply's usage block (non-streamed bodies and server-sent events).

use serde_json::{Map, Value};

/// A model route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Api {
    /// OpenAI `POST /v1/responses`
    Responses,
    /// OpenAI `POST /v1/chat/completions`
    Chat,
    /// Anthropic `POST /v1/messages`
    Messages,
}

impl Api {
    pub fn path(self) -> &'static str {
        match self {
            Api::Responses => "/v1/responses",
            Api::Chat => "/v1/chat/completions",
            Api::Messages => "/v1/messages",
        }
    }
}

/// A request body after the gateway's rewrite.
#[derive(Debug)]
pub struct Request {
    pub body: Map<String, Value>,
    pub model: String,
    pub stream: bool,
    /// The output bound after clamping.
    pub max_out: u64,
}

/// Parse a request body, clamp its output bound to `cap` (setting it when absent), and force usage
/// reporting on a streamed chat call. Errors are the client-facing reason.
pub fn prepare(api: Api, raw: &[u8], cap: u64) -> Result<Request, &'static str> {
    let Ok(Value::Object(mut body)) = serde_json::from_slice::<Value>(raw) else {
        return Err("the body must be a JSON object");
    };
    let model = match body.get("model") {
        Some(Value::String(m)) if !m.is_empty() && m.len() <= 256 => m.clone(),
        _ => return Err("model must be a non-empty string"),
    };
    let stream = match body.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err("stream must be a boolean"),
    };
    let fields: &[&str] = match api {
        Api::Responses => &["max_output_tokens"],
        Api::Chat => &["max_completion_tokens", "max_tokens"],
        Api::Messages => &["max_tokens"],
    };
    let mut max_out = None;
    for f in fields {
        match body.get(*f) {
            None | Some(Value::Null) => {}
            Some(v) => {
                let Some(n) = v.as_u64() else {
                    return Err("the output bound must be a non-negative integer")
                };
                let n = n.min(cap);
                body.insert((*f).to_string(), Value::from(n));
                max_out = Some(max_out.map_or(n, |m: u64| m.max(n)));
            }
        }
    }
    let max_out = match max_out {
        Some(n) => n,
        None => {
            body.insert(fields[0].to_string(), Value::from(cap));
            cap
        }
    };
    if api == Api::Chat && stream {
        let opts = body.entry("stream_options").or_insert_with(|| Value::Object(Map::new()));
        if !opts.is_object() {
            *opts = Value::Object(Map::new());
        }
        opts.as_object_mut()
            .expect("just made an object")
            .insert("include_usage".into(), Value::Bool(true));
    }
    Ok(Request { body, model, stream, max_out })
}

/// Tokens a reply reported. `cached` is part of `input`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
}

const MAX_LINE: usize = 16 << 20;

/// What a reply said about itself: its final usage, if it reported one in full, and the
/// provider's failure, if the reply is one (an error body, or a stream's `response.failed` or
/// `error` event).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ending {
    pub usage: Option<Usage>,
    /// The failure's error type or code, as the provider named it ([`error_type`]): for a stream,
    /// its failure event's (`response.failed` or `error` when the event names none); for a
    /// non-streamed body, its `error` object's, when it has one that names a type.
    pub failure: Option<String>,
    /// A stream event with a `delta` (output text, arguments, reasoning, a chat chunk) came before
    /// any failure: output may have been generated, and billed, so the failure is no proof of
    /// zero usage.
    pub output: bool,
}

/// Reads a reply as it passes and finds its usage and any failure. Feed it every chunk; `finish`
/// (or [`Scanner::ending`]) says what it found.
pub struct Scanner {
    api: Api,
    sse: bool,
    buf: Vec<u8>,
    overflow: bool,
    usage: Usage,
    done: bool,
    anthropic_input_seen: bool,
    anthropic_invalid: bool,
    failure: Option<String>,
    output: bool,
}

impl Scanner {
    pub fn new(api: Api, sse: bool) -> Scanner {
        Scanner {
            api,
            sse,
            buf: Vec::new(),
            overflow: false,
            usage: Usage::default(),
            done: false,
            anthropic_input_seen: false,
            anthropic_invalid: false,
            failure: None,
            output: false,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        if !self.sse {
            if self.buf.len() + chunk.len() > MAX_LINE {
                self.overflow = true;
                self.buf = Vec::new();
            } else if !self.overflow {
                self.buf.extend_from_slice(chunk);
            }
            return;
        }
        let mut rest = chunk;
        while let Some(i) = rest.iter().position(|&b| b == b'\n') {
            let (head, tail) = rest.split_at(i);
            rest = &tail[1..];
            if self.overflow {
                self.overflow = false;
            } else if self.buf.is_empty() {
                self.line(head);
            } else {
                let mut line = std::mem::take(&mut self.buf);
                line.extend_from_slice(head);
                self.line(&line);
                line.clear();
                self.buf = line;
            }
        }
        if !rest.is_empty() && !self.overflow {
            if self.buf.len() + rest.len() > MAX_LINE {
                // A line this long is dropped whole; if it carried the usage, the usage is unknown.
                self.overflow = true;
                self.buf.clear();
            } else {
                self.buf.extend_from_slice(rest);
            }
        }
    }

    fn line(&mut self, line: &[u8]) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(data) = line.strip_prefix(b"data:") else { return };
        // Only events that can carry usage or a failure are parsed; text deltas pass untouched.
        let candidate = contains(data, b"usage") ||
            contains(data, b"response.failed") ||
            contains(data, b"\"type\":\"error\"") ||
            contains(data, b"\"error\":{");
        if candidate && let Ok(v) = serde_json::from_slice::<Value>(data) {
            self.event(&v);
        }
        // Output before the failure; the failure event's own line never counts.
        if self.failure.is_none() && contains(data, b"delta") {
            self.output = true;
        }
    }

    fn event(&mut self, v: &Value) {
        if let Some(f) = stream_failure(self.api, v) {
            self.failure.get_or_insert(f);
        }
        match self.api {
            Api::Responses => {
                // response.completed / response.incomplete / response.failed carry the final usage.
                if let Some(u) = v.pointer("/response/usage").filter(|u| u.is_object()) {
                    self.take_openai(u);
                }
            }
            Api::Chat => {
                if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                    self.take_openai(u);
                }
            }
            Api::Messages => match v.get("type").and_then(Value::as_str) {
                Some("message_start") => {
                    if let Some(u) = v.pointer("/message/usage").filter(|u| u.is_object()) {
                        self.anthropic_merge(u);
                    }
                }
                Some("message_delta") => {
                    if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                        self.done = self.anthropic_merge(u);
                    }
                }
                _ => {}
            },
        }
    }

    fn take_openai(&mut self, u: &Value) {
        match openai_usage(u) {
            Some(x) => {
                self.usage = x;
                self.done = true;
            }
            None => {
                self.usage = Usage::default();
                self.done = false;
            }
        }
    }

    /// Merge the provider's cumulative usage. Input arrives at message_start; the final
    /// output count arrives at message_delta. Malformed fields poison this call's usage.
    fn anthropic_merge(&mut self, u: &Value) -> bool {
        let field = |key: &str| -> Option<Option<u64>> {
            match u.get(key) {
                None => Some(None),
                Some(value) => value.as_u64().map(Some),
            }
        };
        let parsed = (|| {
            Some((
                field("input_tokens")?,
                field("cache_read_input_tokens")?,
                field("cache_creation_input_tokens")?,
                field("output_tokens")?,
            ))
        })();
        let Some((plain, read, write, output)) = parsed else {
            self.anthropic_invalid = true;
            return false;
        };
        if let Some(plain) = plain {
            let read = read.unwrap_or(0);
            let Some(input) =
                plain.checked_add(read).and_then(|n| n.checked_add(write.unwrap_or(0)))
            else {
                self.anthropic_invalid = true;
                return false;
            };
            self.usage.input = input;
            self.usage.cached = read;
            self.anthropic_input_seen = true;
        } else if read.is_some() || write.is_some() {
            // Cache counts without their accompanying uncached input are incomplete.
            self.anthropic_invalid = true;
        }
        if let Some(output) = output {
            self.usage.output = output;
        }
        self.anthropic_input_seen &&
            output.is_some() &&
            !self.anthropic_invalid &&
            self.usage.input.checked_add(self.usage.output).is_some()
    }

    /// The final usage, if the reply reported one in full.
    pub fn finish(self) -> Option<Usage> {
        self.ending().usage
    }

    /// The final usage and the provider's failure. A non-streamed body is a failure only when
    /// the caller says so (an HTTP error status): its error object is then read for the type.
    pub fn ending(mut self) -> Ending {
        if self.sse {
            if !self.buf.is_empty() && !self.overflow {
                let line = std::mem::take(&mut self.buf);
                self.line(&line);
            }
        } else if !self.overflow &&
            let Ok(v) = serde_json::from_slice::<Value>(&self.buf) &&
            let Some(u) = v.get("usage").filter(|u| u.is_object())
        {
            match self.api {
                Api::Responses | Api::Chat => self.take_openai(u),
                Api::Messages => {
                    self.done = self.anthropic_merge(u);
                }
            }
        }
        if !self.sse && !self.overflow {
            self.failure = serde_json::from_slice::<Value>(&self.buf)
                .ok()
                .and_then(|v| v.get("error").filter(|e| e.is_object()).and_then(error_type));
        }
        Ending {
            usage: self.done.then_some(self.usage),
            failure: self.failure,
            output: self.output,
        }
    }
}

/// A stream event that ends the reply as a failure, with its error type: Responses
/// `response.failed` (`response.error`) and `error`; Chat's `{"error": …}` chunk; Messages'
/// `error` event.
fn stream_failure(api: Api, v: &Value) -> Option<String> {
    let kind = v.get("type").and_then(Value::as_str);
    match (api, kind) {
        (Api::Responses, Some("response.failed")) => Some(
            v.pointer("/response/error")
                .and_then(error_type)
                .unwrap_or_else(|| "response.failed".into()),
        ),
        // Responses puts `code` beside `type`; Anthropic nests `error.type`.
        (Api::Responses | Api::Messages, Some("error")) => Some(
            v.get("error")
                .and_then(error_type)
                .or_else(|| error_type(v))
                .unwrap_or_else(|| "error".into()),
        ),
        (Api::Chat, _) => v
            .get("error")
            .filter(|e| e.is_object())
            .map(|e| error_type(e).unwrap_or_else(|| "error".into())),
        _ => None,
    }
}

/// The type or code an error object names (OpenAI `code`, then `type`; Anthropic `type`), only
/// if it is a short token ([`crate::journal::valid_error_type`]) other than the bare `error`.
/// Never the message.
pub fn error_type(e: &Value) -> Option<String> {
    ["code", "type"]
        .iter()
        .filter_map(|k| e.get(*k).and_then(Value::as_str))
        .find(|t| *t != "error" && crate::journal::valid_error_type(t))
        .map(str::to_string)
}

/// Responses (`input_tokens`, `input_tokens_details.cached_tokens`) or Chat (`prompt_tokens`,
/// `prompt_tokens_details.cached_tokens`).
///
/// A field that is present but not a non-negative integer makes the whole usage invalid, hence
/// unknown (`None`): the call is then booked at its reservation, never at a guessed zero.
fn openai_usage(u: &Value) -> Option<Usage> {
    let field = |p: &str| -> Option<Option<u64>> {
        match u.pointer(p) {
            None | Some(Value::Null) => Some(None),
            Some(v) => v.as_u64().map(Some),
        }
    };
    let input = field("/input_tokens")?.or(field("/prompt_tokens")?)?;
    let output = field("/output_tokens")?.or(field("/completion_tokens")?)?;
    let cached = field("/input_tokens_details/cached_tokens")?
        .or(field("/prompt_tokens_details/cached_tokens")?)
        .unwrap_or(0);
    input.checked_add(output)?;
    (cached <= input).then_some(Usage { input, output, cached })
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_clamps_and_sets_bounds() {
        let r =
            prepare(Api::Responses, br#"{"model":"m","max_output_tokens":99999}"#, 100).unwrap();
        assert_eq!((r.max_out, &r.body["max_output_tokens"]), (100, &Value::from(100)));
        let r =
            prepare(Api::Messages, br#"{"model":"m","max_tokens":5,"stream":true}"#, 100).unwrap();
        assert_eq!((r.max_out, r.stream), (5, true));
        let r = prepare(Api::Chat, br#"{"model":"m","stream":true}"#, 7).unwrap();
        assert_eq!(r.body["max_completion_tokens"], 7);
        assert_eq!(r.body["stream_options"]["include_usage"], true);
        let r =
            prepare(Api::Chat, br#"{"model":"m","max_tokens":3,"max_completion_tokens":50}"#, 10)
                .unwrap();
        assert_eq!(
            (r.max_out, &r.body["max_tokens"], &r.body["max_completion_tokens"]),
            (10, &3.into(), &10.into())
        );
        assert_eq!(
            prepare(Api::Chat, br#"{"model":1}"#, 7).unwrap_err(),
            "model must be a non-empty string"
        );
        assert_eq!(
            prepare(Api::Chat, br#"{"model":"m","max_tokens":-1}"#, 7).unwrap_err(),
            "the output bound must be a non-negative integer"
        );
        assert_eq!(prepare(Api::Chat, b"[]", 7).unwrap_err(), "the body must be a JSON object");
    }

    fn scan(api: Api, sse: bool, chunks: &[&str]) -> Option<Usage> {
        let mut s = Scanner::new(api, sse);
        for c in chunks {
            s.feed(c.as_bytes());
        }
        s.finish()
    }

    #[test]
    fn incomplete_malformed_and_overflowing_usage_stays_unknown() {
        for api in [Api::Responses, Api::Chat, Api::Messages] {
            for usage in [
                r#"{"input_tokens":"garbage","output_tokens":1}"#,
                r#"{"input_tokens":1000}"#,
                r#"{"output_tokens":1}"#,
                r#"{"input_tokens":null,"output_tokens":1}"#,
                r#"{"input_tokens":-1,"output_tokens":1}"#,
                r#"{"input_tokens":1.5,"output_tokens":1}"#,
            ] {
                assert_eq!(scan(api, false, &[&format!("{{\"usage\":{usage}}}")]), None);
            }
        }
        assert_eq!(
            scan(
                Api::Messages,
                false,
                &[
                    r#"{"usage":{"input_tokens":18446744073709551615,"cache_creation_input_tokens":1,"output_tokens":1}}"#
                ]
            ),
            None
        );
        assert_eq!(
            scan(
                Api::Messages,
                false,
                &[
                    r#"{"usage":{"input_tokens":10,"cache_read_input_tokens":"bad","output_tokens":1}}"#
                ]
            ),
            None
        );
        assert_eq!(
            scan(
                Api::Responses,
                false,
                &[
                    r#"{"usage":{"input_tokens":1,"input_tokens_details":{"cached_tokens":2},"output_tokens":1}}"#
                ]
            ),
            None
        );
        // An output-only final stream event cannot stand in for the missing input event.
        assert_eq!(
            scan(
                Api::Messages,
                true,
                &["data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":1}}\n"]
            ),
            None
        );
        // A valid final delta must not erase a malformed start event.
        assert_eq!(scan(Api::Messages, true, &[
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":\"bad\",\"output_tokens\":1}}}\n",
            "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":2}}\n",
        ]), None);
    }

    fn ending(api: Api, sse: bool, chunks: &[&str]) -> Ending {
        let mut s = Scanner::new(api, sse);
        for c in chunks {
            s.feed(c.as_bytes());
        }
        s.ending()
    }

    #[test]
    fn failures_in_each_format_name_a_type_never_a_message() {
        let failed = |api, sse, chunks: &[&str]| ending(api, sse, chunks).failure;
        // Output before the failure is recorded; the failure's own event and later lines are not.
        let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"par\"}\n";
        let fail = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"}}}\n";
        assert!(ending(Api::Responses, true, &[delta, fail]).output);
        assert!(!ending(Api::Responses, true, &[fail, delta]).output);
        assert!(
            !ending(Api::Responses, true, &["data: {\"type\":\"response.created\"}\n", fail])
                .output
        );
        assert_eq!(
            failed(Api::Responses, true, &[
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"error\"}\n\n",
                "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"insufficient_quota\",\"message\":\"You have no credits remaining\"},\"usage\":null}}\n\n",
            ]),
            Some("insufficient_quota".into())
        );
        assert_eq!(
            failed(
                Api::Responses,
                true,
                &["data: {\"type\":\"response.failed\",\"response\":{\"error\":null}}\n"]
            ),
            Some("response.failed".into())
        );
        assert_eq!(
            failed(
                Api::Responses,
                true,
                &["data: {\"type\":\"error\",\"code\":null,\"message\":\"bad things\"}\n"]
            ),
            Some("error".into())
        );
        assert_eq!(
            failed(Api::Messages, true, &["event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"]),
            Some("overloaded_error".into())
        );
        assert_eq!(
            failed(
                Api::Chat,
                true,
                &["data: {\"error\":{\"message\":\"quota\",\"type\":\"insufficient_quota\"}}\n\n"]
            ),
            Some("insufficient_quota".into())
        );
        // A message is not a type: a code with a space is not taken.
        assert_eq!(
            failed(
                Api::Responses,
                false,
                &[r#"{"error":{"code":"you have no credits","type":"insufficient_quota"}}"#]
            ),
            Some("insufficient_quota".into())
        );
        assert_eq!(failed(Api::Responses, false, &[r#"{"error":{"message":"x"}}"#]), None);
        // A successful body's `"error": null` and a stream cut short are not failures.
        assert_eq!(
            failed(Api::Responses, false, &[r#"{"status":"completed","error":null}"#]),
            None
        );
        assert_eq!(
            failed(
                Api::Responses,
                true,
                &["data: {\"type\":\"response.output_text.delta\",\"delta\":\"failed\"}\n"]
            ),
            None
        );
        // Usage reported alongside a failure is still read: the caller charges it.
        let e = ending(Api::Responses, true, &[
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"},\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}}\n",
        ]);
        assert_eq!(
            e,
            Ending {
                usage: Some(Usage { input: 4, output: 2, cached: 0 }),
                failure: Some("server_error".into()),
                output: false,
            }
        );
    }

    #[test]
    fn usage_in_each_format() {
        let u = |input, output, cached| Some(Usage { input, output, cached });
        assert_eq!(
            scan(
                Api::Responses,
                false,
                &[
                    r#"{"usage":{"input_tokens":10,"output_tokens":3,"#,
                    r#""input_tokens_details":{"cached_tokens":4}}}"#
                ]
            ),
            u(10, 3, 4)
        );
        assert_eq!(
            scan(
                Api::Responses,
                true,
                &[
                    "event: response.output_text.delta\ndata: {\"delta\":\"usage\"}\n\nevent: response.completed\ndata: {\"response\":{\"usa",
                    "ge\":{\"input_tokens\":7,\"output_tokens\":2}}}\n\n"
                ]
            ),
            u(7, 2, 0)
        );
        assert_eq!(
            scan(
                Api::Chat,
                true,
                &[
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6,\"prompt_tokens_details\":{\"cached_tokens\":1}}}\r\n\r\ndata: [DONE]\n\n"
                ]
            ),
            u(5, 6, 1)
        );
        assert_eq!(scan(Api::Chat, true, &["data: {\"choices\":[],\"usage\":null}\n\n"]), None);
        assert_eq!(
            scan(
                Api::Messages,
                true,
                &[
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":9,\"cache_read_input_tokens\":3,\"output_tokens\":1}}}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":12}}\n\n"
                ]
            ),
            u(12, 12, 3)
        );
        // message_start alone is not the final usage.
        assert_eq!(
            scan(
                Api::Messages,
                true,
                &[
                    "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":9,\"output_tokens\":1}}}\n"
                ]
            ),
            None
        );
        assert_eq!(
            scan(Api::Messages, false, &[r#"{"usage":{"input_tokens":2,"output_tokens":3}}"#]),
            u(2, 3, 0)
        );
        assert_eq!(scan(Api::Chat, false, &["{\"usage\":"]), None);
    }
}
