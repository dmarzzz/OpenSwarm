//! Bounded profile observations from the shared response stage, before output interpretation.
//! This is an in-memory type, not an A14 record or evidence of trusted capture.

use serde_json::Value;

use super::{response, Error, Input, Pins};

/// Largest integer exactly representable by common JSON consumers.
pub const MAX_SAFE_REASONING_TOKENS: u64 = (1 << 53) - 1;

/// Observed values never retain unknown provider strings or malformed JSON fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed<T> {
    Value(T),
    Missing,
    Invalid,
    Unavailable,
}

/// Bounded served-tier vocabulary. An unknown tier is `Observed::Invalid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServedTier {
    Default,
    Auto,
    Priority,
    Flex,
    Scale,
}

impl ServedTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Auto => "auto",
            Self::Priority => "priority",
            Self::Flex => "flex",
            Self::Scale => "scale",
        }
    }

    fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "default" => Some(Self::Default),
            "auto" => Some(Self::Auto),
            "priority" => Some(Self::Priority),
            "flex" => Some(Self::Flex),
            "scale" => Some(Self::Scale),
            _ => None,
        }
    }
}

/// Bounded optional effort vocabulary, independent of whether the request was captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }

    fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "none" => Some(Self::None),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            _ => None,
        }
    }
}

/// An observed nonnegative safe JSON integer. Floats, booleans and negative zero refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasoningTokens(u64);

impl ReasoningTokens {
    pub fn get(self) -> u64 {
        self.0
    }

    fn parse(value: &Value) -> Option<Self> {
        value.as_u64().filter(|n| *n <= MAX_SAFE_REASONING_TOKENS).map(Self)
    }
}

/// Profile agreement is independent of the generic decision verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileVerdict {
    Match,
    Mismatch,
    Unavailable(Error),
}

impl ProfileVerdict {
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::Match => None,
            Self::Mismatch => Some("model-profile"),
            Self::Unavailable(error) => Some(error.code()),
        }
    }
}

/// Fixed Echo profile observed from complete raw response bytes. No raw content is retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EchoProfileObservation {
    pub verdict: ProfileVerdict,
    pub served_tier: Observed<ServedTier>,
    pub reasoning_tokens: Observed<ReasoningTokens>,
    pub effort_echo: Observed<ReasoningEffort>,
}

/// Reuse the strict configuration/transport/envelope stage of `decode` and `decode_echo`.
/// Stage failure makes every field unavailable with the same bounded error precedence.
/// A completed content refusal or invalid decision can still have an observed profile.
/// This neither decodes an additional decision nor establishes gateway/agent consumption.
pub fn observe_echo_profile(
    input: Input<'_>,
    requested_model: &str,
    pins: &Pins<'_>,
) -> EchoProfileObservation {
    match response(input, requested_model, pins) {
        Ok(value) => from_response(&value),
        Err(error) => EchoProfileObservation {
            verdict: ProfileVerdict::Unavailable(error),
            served_tier: Observed::Unavailable,
            reasoning_tokens: Observed::Unavailable,
            effort_echo: Observed::Unavailable,
        },
    }
}

fn field<T>(value: Option<&Value>, parse: fn(&Value) -> Option<T>) -> Observed<T> {
    match value {
        None => Observed::Missing,
        Some(value) => parse(value).map_or(Observed::Invalid, Observed::Value),
    }
}

// Only called after the shared response stage has proved a completed response object.
pub(super) fn from_response(value: &Value) -> EchoProfileObservation {
    let served_tier = field(value.get("service_tier"), ServedTier::parse);
    let reasoning_tokens = match value.get("usage") {
        None => Observed::Missing,
        Some(Value::Object(usage)) => match usage.get("output_tokens_details") {
            None => Observed::Missing,
            Some(Value::Object(details)) => {
                field(details.get("reasoning_tokens"), ReasoningTokens::parse)
            }
            _ => Observed::Invalid,
        },
        _ => Observed::Invalid,
    };
    let effort_echo = match value.get("reasoning") {
        None | Some(Value::Null) => Observed::Missing,
        Some(Value::Object(reasoning)) => field(reasoning.get("effort"), ReasoningEffort::parse),
        _ => Observed::Invalid,
    };
    let matches = served_tier == Observed::Value(ServedTier::Default) &&
        reasoning_tokens == Observed::Value(ReasoningTokens(0)) &&
        matches!(effort_echo, Observed::Missing | Observed::Value(ReasoningEffort::None));
    EchoProfileObservation {
        verdict: if matches { ProfileVerdict::Match } else { ProfileVerdict::Mismatch },
        served_tier,
        reasoning_tokens,
        effort_echo,
    }
}
