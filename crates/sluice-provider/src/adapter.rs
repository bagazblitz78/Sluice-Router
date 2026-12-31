use crate::wire::{Decoder, anthropic, gemini, ollama, openai, responses};
use serde_json::{Value, json};
use sluice_config::ProviderKind;
use sluice_core::{ChatRequest, ChatResponse, Part, Price, Pricing, Usage, sse::Framing};
use std::sync::Arc;

/// A model entry reported by a provider's list endpoint.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listed {
    pub id: String,
    pub display_name: Option<String>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub pricing: Option<Pricing>,
}

/// Per-model facts an adapter needs to build a request.
pub struct Target<'a> {
    pub model: &'a str,
    pub max_output: u64,
    pub context_window: Option<u64>,
}

pub struct Call {
    /// Appended to the provider base URL.
    pub path: String,
    pub body: Value,
}

pub struct Embeddings {
    pub vectors: Vec<Value>,
    pub usage: Option<Usage>,
}

/// Everything protocol-specific about a provider. Implement this and add an
/// arm to `adapter_for` to support a new API; routing needs no changes.
pub trait Adapter: Send + Sync {
    /// Requested features this protocol cannot express. Such models are
    /// excluded rather than having the feature dropped.
    fn objection(&self, r: &ChatRequest) -> Option<String>;
    fn chat(&self, r: &ChatRequest, t: &Target<'_>, stream: bool) -> Call;
    fn parse(&self, v: &Value) -> Result<ChatResponse, String>;
    fn decoder(&self) -> Box<dyn Decoder>;
    fn framing(&self) -> Framing {
        Framing::Sse
    }
    fn auth_header(&self, key: &str) -> (&'static str, String) {
        ("authorization", format!("Bearer {key}"))
    }
    fn static_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }
    fn models_path(&self) -> &'static str {
        "/models"
    }
    fn parse_models(&self, v: &Value) -> Vec<Listed>;
    /// Embedding request for `inputs`, if the protocol has one.
    fn embed(&self, _model: &str, _inputs: &[String], _dimensions: Option<u64>) -> Option<Call> {
        None
    }
    fn parse_embed(&self, _v: &Value) -> Result<Embeddings, String> {
        Err("embeddings are not supported".into())
    }
}

/// First extra field that would change output but cannot be forwarded.
fn extra_objection(r: &ChatRequest, allowed: &[&str]) -> Option<String> {
    let k = r.extra.keys().find(|k| !allowed.contains(&k.as_str()) && !openai::INERT.contains(&k.as_str()))?;
    Some(format!("field {k:?} is not supported by this provider"))
}
fn remote_media(r: &ChatRequest) -> bool {
    r.messages.iter().flat_map(|m| &m.content).any(|p| matches!(p, Part::Image { url, .. } if !url.starts_with("data:")))
}

/// Fields forwarded to OpenAI-compatible servers. Anything else is refused:
/// some upstreams accept fields that pick another model or buy extras
/// (`models`, `plugins`, `best_of`), which would escape budgets and policy.
const COMPATIBLE: &[&str] = &[
    "logit_bias",
    "frequency_penalty",
    "presence_penalty",
    "repetition_penalty",
    "repeat_penalty",
    "top_k",
    "min_p",
    "top_a",
    "typical_p",
    "verbosity",
    "reasoning",
    "include_reasoning",
    "enable_thinking",
    "chat_template_kwargs",
    "cache_prompt",
    "grammar",
    "guided_json",
    "guided_regex",
    "guided_choice",
    "guided_grammar",
    "structured_outputs",
];

pub fn adapter_for(kind: ProviderKind) -> Arc<dyn Adapter> {
    adapter_with(kind, &[])
}
/// `forward` names further fields the operator lets through.
pub fn adapter_with(kind: ProviderKind, forward: &[String]) -> Arc<dyn Adapter> {
    use ProviderKind::*;
    let compat = |d, router| Arc::new(OpenAi { d, router, forward: forward.to_vec() }) as Arc<dyn Adapter>;
    match kind {
        OpenaiCompatible | Ninerouter | LlamaCpp | Vllm => compat(openai::Dialect::default(), false),
        Openrouter => compat(openai::Dialect { cache_control: true, ..Default::default() }, true),
        Openai => compat(openai::Dialect { completion_tokens_field: true, developer_role: true, cache_control: false }, false),
        OpenaiResponses => Arc::new(Responses),
        Anthropic => Arc::new(Claude),
        Gemini => Arc::new(GeminiApi),
        Ollama => Arc::new(OllamaApi),
    }
}

struct OpenAi {
    d: openai::Dialect,
    router: bool,
    forward: Vec<String>,
}
impl Adapter for OpenAi {
    fn objection(&self, r: &ChatRequest) -> Option<String> {
        let allowed: Vec<&str> = COMPATIBLE.iter().copied().chain(self.forward.iter().map(String::as_str)).collect();
        extra_objection(r, &allowed)
    }
    fn chat(&self, r: &ChatRequest, t: &Target<'_>, stream: bool) -> Call {
        Call { path: "/chat/completions".into(), body: openai::build_request(r, t.model, stream, t.max_output, self.d) }
    }
    fn parse(&self, v: &Value) -> Result<ChatResponse, String> {
        openai::parse_response(v)
    }
    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(openai::ChatDecoder::default())
    }
    fn parse_models(&self, v: &Value) -> Vec<Listed> {
        let list = v["data"].as_array().or_else(|| v["models"].as_array()).or_else(|| v.as_array());
        list.into_iter()
            .flatten()
            .filter_map(|m| {
                Some(Listed {
                    id: m["id"].as_str()?.into(),
                    display_name: m["name"].as_str().map(String::from),
                    context_window: ["context_length", "context_window", "max_model_len"].iter().find_map(|k| m[k].as_u64()),
                    max_output_tokens: m
                        .pointer("/top_provider/max_completion_tokens")
                        .or(m.get("max_output_tokens"))
                        .and_then(Value::as_u64),
                    pricing: self.router.then(|| router_pricing(&m["pricing"])).flatten(),
                })
            })
            .collect()
    }
    fn embed(&self, model: &str, inputs: &[String], dimensions: Option<u64>) -> Option<Call> {
        let mut b = json!({"model": model, "input": inputs, "encoding_format": "float"});
        if let Some(d) = dimensions {
            b["dimensions"] = json!(d);
        }
        Some(Call { path: "/embeddings".into(), body: b })
    }
    fn parse_embed(&self, v: &Value) -> Result<Embeddings, String> {
        let mut d: Vec<&Value> = v["data"].as_array().ok_or("embedding response has no data")?.iter().collect();
        d.sort_by_key(|x| x["index"].as_u64());
        Ok(Embeddings { vectors: d.into_iter().map(|x| x["embedding"].clone()).collect(), usage: openai::parse_usage(&v["usage"]) })
    }
}

/// OpenRouter quotes decimal strings per token; Sluice stores per million.
fn router_pricing(p: &Value) -> Option<Pricing> {
    let price = |k: &str| -> Option<Price> {
        let s = p[k].as_str()?;
        let (int, frac) = s.split_once('.').unwrap_or((s, ""));
        // Shift six places, then round up beyond the representable precision.
        let digits = format!("{frac:0<12}");
        let (keep, rest) = digits.split_at_checked(12)?;
        let v: i64 = format!("{int}{keep}").parse().ok()?;
        Some(Price(v + rest.bytes().any(|b| b != b'0') as i64))
    };
    let request = p["request"].as_str().unwrap_or("0");
    Some(Pricing {
        input: price("prompt")?,
        output: price("completion")?,
        cached_input: price("input_cache_read"),
        cache_write: price("input_cache_write"),
        reasoning: price("internal_reasoning").filter(|p| p.0 > 0),
        per_request: request.parse().ok()?,
    })
}

struct Responses;
impl Adapter for Responses {
    fn objection(&self, r: &ChatRequest) -> Option<String> {
        if !r.stop.is_empty() || r.seed.is_some() {
            return Some("stop sequences and seed are not supported by the Responses API".into());
        }
        if r.has_audio() {
            return Some("audio input is not supported by this adapter".into());
        }
        extra_objection(r, &["verbosity"])
    }
    fn chat(&self, r: &ChatRequest, t: &Target<'_>, stream: bool) -> Call {
        Call { path: "/responses".into(), body: responses::build_request(r, t.model, stream, t.max_output) }
    }
    fn parse(&self, v: &Value) -> Result<ChatResponse, String> {
        responses::parse_response(v)
    }
    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(responses::ResponsesDecoder::default())
    }
    fn parse_models(&self, v: &Value) -> Vec<Listed> {
        OpenAi { d: Default::default(), router: false, forward: vec![] }.parse_models(v)
    }
}

struct Claude;
impl Adapter for Claude {
    fn objection(&self, r: &ChatRequest) -> Option<String> {
        if r.seed.is_some() {
            return Some("seed is not supported by the Messages API".into());
        }
        if r.has_audio() {
            return Some("audio input is not supported by the Messages API".into());
        }
        if r.response_format == sluice_core::ResponseFormat::JsonObject {
            return Some("schema-less JSON mode is not supported by the Messages API".into());
        }
        if r.temperature.is_some() && r.top_p.is_some() {
            return Some("temperature and top_p cannot be combined on the Messages API".into());
        }
        extra_objection(r, &["thinking", "top_k"])
    }
    fn chat(&self, r: &ChatRequest, t: &Target<'_>, stream: bool) -> Call {
        Call { path: "/messages".into(), body: anthropic::build_request(r, t.model, stream, t.max_output) }
    }
    fn parse(&self, v: &Value) -> Result<ChatResponse, String> {
        anthropic::parse_response(v)
    }
    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(anthropic::MessagesDecoder::default())
    }
    fn auth_header(&self, key: &str) -> (&'static str, String) {
        ("x-api-key", key.into())
    }
    fn static_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[("anthropic-version", "2023-06-01")]
    }
    fn models_path(&self) -> &'static str {
        "/models?limit=1000"
    }
    fn parse_models(&self, v: &Value) -> Vec<Listed> {
        let list = v["data"].as_array().into_iter().flatten();
        list.filter_map(|m| {
            Some(Listed {
                id: m["id"].as_str()?.into(),
                display_name: m["display_name"].as_str().map(String::from),
                context_window: m["max_input_tokens"].as_u64(),
                max_output_tokens: m["max_tokens"].as_u64(),
                pricing: None,
            })
        })
        .collect()
    }
}

struct GeminiApi;
impl Adapter for GeminiApi {
    fn objection(&self, r: &ChatRequest) -> Option<String> {
        if remote_media(r) {
            return Some("image URLs must be inlined as data: URIs for Gemini".into());
        }
        extra_objection(r, &[])
    }
    fn chat(&self, r: &ChatRequest, t: &Target<'_>, stream: bool) -> Call {
        let verb = if stream { "streamGenerateContent?alt=sse" } else { "generateContent" };
        Call { path: format!("/models/{}:{verb}", t.model), body: gemini::build_request(r, t.max_output) }
    }
    fn parse(&self, v: &Value) -> Result<ChatResponse, String> {
        gemini::parse_response(v)
    }
    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(gemini::GeminiDecoder::default())
    }
    fn auth_header(&self, key: &str) -> (&'static str, String) {
        ("x-goog-api-key", key.into())
    }
    fn models_path(&self) -> &'static str {
        "/models?pageSize=1000"
    }
    fn parse_models(&self, v: &Value) -> Vec<Listed> {
        let list = v["models"].as_array().into_iter().flatten();
        list.filter_map(|m| {
            Some(Listed {
                id: m["name"].as_str()?.trim_start_matches("models/").into(),
                display_name: m["displayName"].as_str().map(String::from),
                context_window: m["inputTokenLimit"].as_u64(),
                max_output_tokens: m["outputTokenLimit"].as_u64(),
                pricing: None,
            })
        })
        .collect()
    }
}

struct OllamaApi;
impl Adapter for OllamaApi {
    fn objection(&self, r: &ChatRequest) -> Option<String> {
        if remote_media(r) {
            return Some("image URLs must be inlined as data: URIs for Ollama".into());
        }
        if r.has_audio() {
            return Some("audio input is not supported by Ollama".into());
        }
        if matches!(r.tool_choice, Some(sluice_core::ToolChoice::Required | sluice_core::ToolChoice::Named(_))) {
            return Some("forced tool choice is not supported by Ollama".into());
        }
        extra_objection(r, &["top_k"])
    }
    fn chat(&self, r: &ChatRequest, t: &Target<'_>, stream: bool) -> Call {
        Call { path: "/api/chat".into(), body: ollama::build_request(r, t.model, stream, t.max_output, t.context_window) }
    }
    fn parse(&self, v: &Value) -> Result<ChatResponse, String> {
        ollama::parse_response(v)
    }
    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(ollama::OllamaDecoder::default())
    }
    fn framing(&self) -> Framing {
        Framing::Ndjson
    }
    fn models_path(&self) -> &'static str {
        "/api/tags"
    }
    fn parse_models(&self, v: &Value) -> Vec<Listed> {
        v["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some(Listed { id: m["name"].as_str()?.into(), ..Default::default() }))
            .collect()
    }
    fn embed(&self, model: &str, inputs: &[String], dimensions: Option<u64>) -> Option<Call> {
        let mut b = json!({"model": model, "input": inputs});
        if let Some(d) = dimensions {
            b["dimensions"] = json!(d);
        }
        Some(Call { path: "/api/embed".into(), body: b })
    }
    fn parse_embed(&self, v: &Value) -> Result<Embeddings, String> {
        Ok(Embeddings {
            vectors: v["embeddings"].as_array().ok_or("embedding response has no embeddings")?.clone(),
            usage: v["prompt_eval_count"].as_u64().map(|input| Usage { input, ..Default::default() }),
        })
    }
}
