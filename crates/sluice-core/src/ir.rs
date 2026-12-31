//! Provider-neutral request, response, and stream-event model.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    /// `url` is http(s) or a `data:` URI.
    Image {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Audio {
        data: String,
        format: String,
    },
    /// Provider reasoning that must be replayed verbatim (Anthropic thinking).
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON text exactly as generated.
    pub arguments: String,
    /// Opaque provider data that must accompany the call when it is replayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: Vec<Part>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// Anthropic-style prompt cache breakpoint after this message.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_breakpoint: bool,
}

impl Message {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![Part::Text { text: text.into() }],
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
            is_error: false,
            cache_breakpoint: false,
        }
    }
    pub fn tool_result(id: impl Into<String>, text: impl Into<String>, is_error: bool) -> Self {
        Self { tool_call_id: Some(id.into()), is_error, ..Self::text(Role::Tool, text) }
    }
    /// Concatenated text parts.
    pub fn joined_text(&self) -> String {
        let mut it = self.texts();
        let first = it.next().unwrap_or_default().to_string();
        it.fold(first, |mut acc, t| {
            acc.push('\n');
            acc.push_str(t);
            acc
        })
    }
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.content.iter().filter_map(|p| match p {
            Part::Text { text } => Some(text.as_str()),
            _ => None,
        })
    }
    pub fn is_instruction(&self) -> bool {
        matches!(self.role, Role::System | Role::Developer)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    #[default]
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        schema: Value,
        strict: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<ToolDef>,
    #[serde(default)]
    pub tool_choice: Option<ToolChoice>,
    #[serde(default)]
    pub parallel_tool_calls: Option<bool>,
    #[serde(default)]
    pub response_format: ResponseFormat,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub stop: Vec<String>,
    #[serde(default)]
    pub seed: Option<i64>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub include_usage: bool,
    /// Fields Sluice does not model. They are forwarded only to adapters that
    /// declare support; other models become ineligible rather than losing them.
    #[serde(default)]
    pub extra: Map<String, Value>,
}

impl ChatRequest {
    pub fn has_images(&self) -> bool {
        self.messages.iter().any(|m| m.content.iter().any(|p| matches!(p, Part::Image { .. })))
    }
    pub fn has_audio(&self) -> bool {
        self.messages.iter().any(|m| m.content.iter().any(|p| matches!(p, Part::Audio { .. })))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Usage {
    /// All input tokens, including cached ones.
    pub input: u64,
    /// All output tokens, including reasoning.
    pub output: u64,
    #[serde(default)]
    pub cached_input: u64,
    #[serde(default)]
    pub cache_write: u64,
    #[serde(default)]
    pub reasoning: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input + self.output
    }
    /// Merge a later partial report; providers send cumulative values.
    pub fn merge(&mut self, o: &Usage) {
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
        self.cached_input = self.cached_input.max(o.cached_input);
        self.cache_write = self.cache_write.max(o.cache_write);
        self.reasoning = self.reasoning.max(o.reasoning);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
}

impl FinishReason {
    pub fn openai(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolCalls => "tool_calls",
            Self::ContentFilter => "content_filter",
        }
    }
    pub fn anthropic(self) -> &'static str {
        match self {
            Self::Stop => "end_turn",
            Self::Length => "max_tokens",
            Self::ToolCalls => "tool_use",
            Self::ContentFilter => "refusal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatResponse {
    pub text: String,
    #[serde(default)]
    pub reasoning: String,
    /// Signed provider thinking blocks, in order, for verbatim replay.
    #[serde(default)]
    pub thinking: Vec<Part>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    pub finish: FinishReason,
    /// `None` when the provider did not report usage.
    #[serde(default)]
    pub usage: Option<Usage>,
}

/// Unified stream protocol. Adapters produce it; client encoders consume it.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ReasoningSignature(String),
    ToolStart { index: usize, id: String, name: String, signature: Option<String> },
    ToolArgs { index: usize, delta: String },
    ToolEnd { index: usize },
    Usage(Usage),
    Warning(String),
    Finish(FinishReason),
    Error(GatewayError),
}

impl PartialEq for GatewayError {
    fn eq(&self, o: &Self) -> bool {
        self.kind == o.kind && self.message == o.message
    }
}
use crate::GatewayError;

impl StreamEvent {
    /// Events that expose generated content; the first one commits a stream.
    pub fn is_content(&self) -> bool {
        matches!(self, Self::TextDelta(_) | Self::ReasoningDelta(_) | Self::ToolStart { .. } | Self::ToolArgs { .. })
    }
}

/// Folds stream events into a complete response.
#[derive(Debug, Default)]
pub struct Aggregator {
    pub text: String,
    pub reasoning: String,
    pub thinking: Vec<Part>,
    open_block: bool,
    pub tools: Vec<ToolCall>,
    pub usage: Option<Usage>,
    pub finish: Option<FinishReason>,
}

impl Aggregator {
    pub fn push(&mut self, ev: &StreamEvent) {
        match ev {
            StreamEvent::TextDelta(t) => self.text.push_str(t),
            StreamEvent::ReasoningDelta(t) => {
                self.reasoning.push_str(t);
                match self.thinking.last_mut() {
                    Some(Part::Thinking { text, .. }) if self.open_block => text.push_str(t),
                    _ => self.thinking.push(Part::Thinking { text: t.clone(), signature: None }),
                }
                self.open_block = true;
            }
            StreamEvent::ReasoningSignature(s) => {
                match self.thinking.last_mut() {
                    Some(Part::Thinking { signature, .. }) if self.open_block => *signature = Some(s.clone()),
                    _ => self.thinking.push(Part::Thinking { text: String::new(), signature: Some(s.clone()) }),
                }
                self.open_block = false;
            }
            StreamEvent::ToolStart { id, name, signature, .. } => {
                self.tools.push(ToolCall { id: id.clone(), name: name.clone(), arguments: String::new(), signature: signature.clone() })
            }
            StreamEvent::ToolArgs { index, delta } => {
                if let Some(t) = self.tools.get_mut(*index) {
                    t.arguments.push_str(delta);
                }
            }
            StreamEvent::Usage(u) => self.usage.get_or_insert_with(Usage::default).merge(u),
            StreamEvent::Finish(f) => self.finish = Some(*f),
            StreamEvent::ToolEnd { .. } | StreamEvent::Warning(_) | StreamEvent::Error(_) => {}
        }
    }

    pub fn finish(self) -> ChatResponse {
        ChatResponse {
            text: self.text,
            reasoning: self.reasoning,
            thinking: self.thinking,
            finish: self.finish.unwrap_or(FinishReason::Stop),
            tool_calls: self.tools,
            usage: self.usage,
        }
    }
}

/// Expands a complete response into the equivalent event sequence.
pub fn response_events(r: &ChatResponse) -> Vec<StreamEvent> {
    let mut out = Vec::new();
    if r.thinking.is_empty() && !r.reasoning.is_empty() {
        out.push(StreamEvent::ReasoningDelta(r.reasoning.clone()));
    }
    for p in &r.thinking {
        if let Part::Thinking { text, signature } = p {
            if !text.is_empty() {
                out.push(StreamEvent::ReasoningDelta(text.clone()));
            }
            out.extend(signature.clone().map(StreamEvent::ReasoningSignature));
        }
    }
    if !r.text.is_empty() {
        out.push(StreamEvent::TextDelta(r.text.clone()));
    }
    for (index, t) in r.tool_calls.iter().enumerate() {
        out.push(StreamEvent::ToolStart { index, id: t.id.clone(), name: t.name.clone(), signature: t.signature.clone() });
        out.push(StreamEvent::ToolArgs { index, delta: t.arguments.clone() });
        out.push(StreamEvent::ToolEnd { index });
    }
    if let Some(u) = r.usage {
        out.push(StreamEvent::Usage(u));
    }
    out.push(StreamEvent::Finish(r.finish));
    out
}
