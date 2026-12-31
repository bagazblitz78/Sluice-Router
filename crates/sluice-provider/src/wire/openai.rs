//! OpenAI Chat Completions.

use super::*;
use serde_json::json;
use sluice_core::*;

/// Fields with no effect on generated content; safe to omit elsewhere.
pub const INERT: &[&str] =
    &["user", "metadata", "store", "service_tier", "prompt_cache_key", "safety_identifier", "prompt_cache_retention"];

pub fn parse_request(v: Value) -> Result<ChatRequest, GatewayError> {
    let Value::Object(mut m) = v else { return Err(bad("request body must be a JSON object")) };
    let mut r =
        ChatRequest { model: take(&mut m, "model").and_then(|v| v.as_str().map(String::from)).unwrap_or_default(), ..Default::default() };
    if take(&mut m, "n").is_some_and(|n| n != 1) {
        return Err(GatewayError::new(ErrorKind::UnsupportedFeature, "n greater than 1 is not supported"));
    }
    for k in ["logprobs", "top_logprobs", "functions", "function_call", "audio", "prediction", "web_search_options"] {
        if take(&mut m, k).is_some_and(|v| v != false && v != 0) {
            return Err(GatewayError::new(ErrorKind::UnsupportedFeature, format!("{k} is not supported")));
        }
    }
    if let Some(x) = take(&mut m, "modalities")
        && x != json!(["text"])
    {
        return Err(GatewayError::new(ErrorKind::UnsupportedFeature, "only text output is supported"));
    }
    let msgs = take(&mut m, "messages").ok_or_else(|| bad("messages is required"))?;
    let msgs = msgs.as_array().ok_or_else(|| bad("messages must be an array"))?;
    if msgs.is_empty() {
        return Err(bad("messages must not be empty"));
    }
    r.messages = msgs
        .iter()
        .enumerate()
        .map(|(i, m)| message(m).map_err(|e| bad(format!("messages[{i}]: {}", e.message))))
        .collect::<Result<_, _>>()?;
    if let Some(t) = take(&mut m, "tools") {
        r.tools = t.as_array().ok_or_else(|| bad("tools must be an array"))?.iter().map(tool).collect::<Result<_, _>>()?;
    }
    r.tool_choice = take(&mut m, "tool_choice").map(|v| tool_choice(&v)).transpose()?;
    r.parallel_tool_calls = take(&mut m, "parallel_tool_calls").and_then(|v| v.as_bool());
    r.response_format = take(&mut m, "response_format").map(|v| response_format(&v)).transpose()?.unwrap_or_default();
    let uint = |k: &str, v: Option<Value>| {
        v.map(|v| v.as_u64().filter(|n| *n > 0).ok_or_else(|| bad(format!("{k} must be a positive integer")))).transpose()
    };
    let legacy = uint("max_tokens", take(&mut m, "max_tokens"))?;
    r.max_output_tokens = uint("max_completion_tokens", take(&mut m, "max_completion_tokens"))?.or(legacy);
    let num = |k: &str, v: Option<Value>| v.map(|v| v.as_f64().ok_or_else(|| bad(format!("{k} must be a number")))).transpose();
    r.temperature = num("temperature", take(&mut m, "temperature"))?;
    r.top_p = num("top_p", take(&mut m, "top_p"))?;
    r.seed = take(&mut m, "seed").and_then(|v| v.as_i64());
    r.reasoning_effort = take(&mut m, "reasoning_effort").and_then(|v| v.as_str().map(String::from));
    r.stop = match take(&mut m, "stop") {
        Some(Value::String(s)) => vec![s],
        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        _ => vec![],
    };
    r.stream = take(&mut m, "stream").and_then(|v| v.as_bool()).unwrap_or(false);
    r.include_usage = take(&mut m, "stream_options").is_some_and(|o| o["include_usage"] == true);
    m.retain(|_, v| !v.is_null());
    service_tier(&mut m)?;
    r.extra = m;
    Ok(r)
}

fn message(v: &Value) -> Result<Message, GatewayError> {
    let role = match v["role"].as_str() {
        Some("system") => Role::System,
        Some("developer") => Role::Developer,
        Some("user") => Role::User,
        Some("assistant") => Role::Assistant,
        Some("tool") => Role::Tool,
        other => return Err(bad(format!("unsupported role {other:?}"))),
    };
    let mut m = Message::text(role, "");
    m.content.clear();
    if let Some(t) = s(v, "reasoning_content").or_else(|| s(v, "reasoning")).filter(|t| !t.is_empty()) {
        m.content.push(Part::Thinking { text: t, signature: None });
    }
    match &v["content"] {
        Value::Null => {}
        Value::String(t) => m.content.push(Part::Text { text: t.clone() }),
        Value::Array(parts) => {
            for p in parts {
                m.cache_breakpoint |= p.get("cache_control").is_some_and(|c| !c.is_null());
                m.content.push(match p["type"].as_str() {
                    Some("text") => Part::Text { text: s(p, "text").ok_or_else(|| bad("text part without text"))? },
                    Some("refusal") => Part::Text { text: s(p, "refusal").unwrap_or_default() },
                    Some("image_url") => Part::Image {
                        url: s(&p["image_url"], "url").ok_or_else(|| bad("image_url.url is required"))?,
                        detail: s(&p["image_url"], "detail"),
                    },
                    Some("input_audio") => Part::Audio {
                        data: s(&p["input_audio"], "data").ok_or_else(|| bad("input_audio.data is required"))?,
                        format: s(&p["input_audio"], "format").unwrap_or_else(|| "wav".into()),
                    },
                    other => {
                        return Err(GatewayError::new(
                            ErrorKind::UnsupportedFeature,
                            format!("content part type {other:?} is not supported"),
                        ));
                    }
                });
            }
        }
        _ => return Err(bad("content must be a string or an array")),
    }
    for t in v["tool_calls"].as_array().into_iter().flatten() {
        m.tool_calls.push(ToolCall {
            id: s(t, "id").ok_or_else(|| bad("tool call without id"))?,
            name: s(&t["function"], "name").ok_or_else(|| bad("tool call without function name"))?,
            arguments: s(&t["function"], "arguments").unwrap_or_default(),
            signature: t.pointer("/extra_content/google/thought_signature").and_then(|v| v.as_str().map(String::from)),
        });
    }
    m.tool_call_id = s(v, "tool_call_id");
    if role == Role::Tool && m.tool_call_id.is_none() {
        return Err(bad("tool message without tool_call_id"));
    }
    m.name = s(v, "name");
    Ok(m)
}

fn tool(v: &Value) -> Result<ToolDef, GatewayError> {
    if v["type"] != "function" {
        return Err(GatewayError::new(ErrorKind::UnsupportedFeature, format!("tool type {} is not supported", v["type"])));
    }
    let f = &v["function"];
    Ok(ToolDef {
        name: s(f, "name").ok_or_else(|| bad("tool without a name"))?,
        description: s(f, "description"),
        parameters: f.get("parameters").filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({"type":"object","properties":{}})),
        strict: f["strict"].as_bool(),
    })
}

fn tool_choice(v: &Value) -> Result<ToolChoice, GatewayError> {
    Ok(match v.as_str() {
        Some("auto") => ToolChoice::Auto,
        Some("none") => ToolChoice::None,
        Some("required") => ToolChoice::Required,
        _ => ToolChoice::Named(s(&v["function"], "name").ok_or_else(|| bad("unsupported tool_choice"))?),
    })
}

fn response_format(v: &Value) -> Result<ResponseFormat, GatewayError> {
    Ok(match v["type"].as_str() {
        Some("text") => ResponseFormat::Text,
        Some("json_object") => ResponseFormat::JsonObject,
        Some("json_schema") => {
            let j = &v["json_schema"];
            ResponseFormat::JsonSchema {
                name: s(j, "name").unwrap_or_else(|| "response".into()),
                schema: j.get("schema").filter(|x| x.is_object()).cloned().ok_or_else(|| bad("json_schema.schema is required"))?,
                strict: j["strict"].as_bool().unwrap_or(false),
            }
        }
        _ => return Err(bad("unsupported response_format")),
    })
}

/// Dialect differences among OpenAI-compatible servers.
#[derive(Clone, Copy, Default)]
pub struct Dialect {
    /// OpenAI itself requires `max_completion_tokens`.
    pub completion_tokens_field: bool,
    pub cache_control: bool,
    pub developer_role: bool,
}

pub fn build_request(r: &ChatRequest, model: &str, stream: bool, max_output: u64, d: Dialect) -> Value {
    let mut o = r.extra.clone();
    o.insert("model".into(), json!(model));
    o.insert("messages".into(), r.messages.iter().map(|m| build_message(m, d)).collect());
    if !r.tools.is_empty() {
        let tools = r.tools.iter().map(|t| {
            let mut f = json!({"name": t.name, "parameters": t.parameters});
            if let Some(d) = &t.description {
                f["description"] = json!(d);
            }
            if let Some(s) = t.strict {
                f["strict"] = json!(s);
            }
            json!({"type": "function", "function": f})
        });
        o.insert("tools".into(), tools.collect());
        if let Some(c) = &r.tool_choice {
            o.insert(
                "tool_choice".into(),
                match c {
                    ToolChoice::Auto => json!("auto"),
                    ToolChoice::None => json!("none"),
                    ToolChoice::Required => json!("required"),
                    ToolChoice::Named(n) => json!({"type":"function","function":{"name":n}}),
                },
            );
        }
        if let Some(p) = r.parallel_tool_calls {
            o.insert("parallel_tool_calls".into(), json!(p));
        }
    }
    match &r.response_format {
        ResponseFormat::Text => {}
        ResponseFormat::JsonObject => {
            o.insert("response_format".into(), json!({"type":"json_object"}));
        }
        ResponseFormat::JsonSchema { name, schema, strict } => {
            o.insert("response_format".into(), json!({"type":"json_schema","json_schema":{"name":name,"schema":schema,"strict":strict}}));
        }
    }
    o.insert(if d.completion_tokens_field { "max_completion_tokens" } else { "max_tokens" }.into(), json!(max_output));
    let mut opt = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            o.insert(k.into(), v);
        }
    };
    opt("temperature", r.temperature.map(|x| json!(x)));
    opt("top_p", r.top_p.map(|x| json!(x)));
    opt("seed", r.seed.map(|x| json!(x)));
    opt("reasoning_effort", r.reasoning_effort.as_ref().map(|x| json!(x)));
    opt("stop", (!r.stop.is_empty()).then(|| json!(r.stop)));
    opt("stream", stream.then(|| json!(true)));
    opt("stream_options", stream.then(|| json!({"include_usage": true})));
    Value::Object(o)
}

fn build_message(m: &Message, d: Dialect) -> Value {
    let role = match m.role {
        Role::Developer if !d.developer_role => Role::System,
        r => r,
    };
    let mut o = json!({ "role": role });
    let cc = m.cache_breakpoint && d.cache_control;
    let plain = !cc && m.content.iter().all(|p| matches!(p, Part::Text { .. } | Part::Thinking { .. })) && m.texts().count() <= 1;
    if plain {
        // Assistant turns that only call tools carry null content.
        o["content"] = m.texts().next().filter(|t| !t.is_empty() || m.tool_calls.is_empty()).map_or(Value::Null, |t| json!(t));
    } else {
        let mut parts: Vec<Value> = m
            .content
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } => Some(json!({"type":"text","text":text})),
                Part::Image { url, detail } => {
                    let mut i = json!({"url": url});
                    if let Some(d) = detail {
                        i["detail"] = json!(d);
                    }
                    Some(json!({"type":"image_url","image_url":i}))
                }
                Part::Audio { data, format } => Some(json!({"type":"input_audio","input_audio":{"data":data,"format":format}})),
                Part::Thinking { .. } => None,
            })
            .collect();
        if let Some(l) = parts.last_mut().filter(|_| cc) {
            l["cache_control"] = json!({"type":"ephemeral"});
        }
        o["content"] = parts.into();
    }
    if !m.tool_calls.is_empty() {
        o["tool_calls"] = m.tool_calls.iter().map(call_json).collect();
    }
    if let Some(i) = &m.tool_call_id {
        o["tool_call_id"] = json!(i);
    }
    if let Some(n) = m.name.as_ref().filter(|_| m.role != Role::Tool) {
        o["name"] = json!(n);
    }
    o
}

fn call_json(t: &ToolCall) -> Value {
    let mut c = json!({"id": t.id, "type": "function", "function": {"name": t.name, "arguments": t.arguments}});
    if let Some(s) = &t.signature {
        c["extra_content"] = json!({"google":{"thought_signature": s}});
    }
    c
}

pub fn parse_usage(u: &Value) -> Option<Usage> {
    if !u.is_object() || (u.get("prompt_tokens").is_none() && u.get("completion_tokens").is_none()) {
        return None;
    }
    let mut x = Usage {
        input: n(u, "prompt_tokens"),
        output: n(u, "completion_tokens"),
        cached_input: n(&u["prompt_tokens_details"], "cached_tokens").max(n(u, "prompt_cache_hit_tokens")),
        cache_write: n(&u["prompt_tokens_details"], "cache_write_tokens"),
        reasoning: n(&u["completion_tokens_details"], "reasoning_tokens"),
    };
    // Some servers report reasoning outside completion_tokens; the total shows it.
    let total = n(u, "total_tokens");
    if total > x.input + x.output {
        x.output = total - x.input;
    }
    Some(x)
}

fn finish(v: &str) -> FinishReason {
    match v {
        "length" => FinishReason::Length,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

pub fn parse_response(v: &Value) -> Result<ChatResponse, String> {
    let c = v["choices"].get(0).ok_or("response has no choices")?;
    let m = &c["message"];
    if !m.is_object() {
        return Err("choice has no message".into());
    }
    let msg = message(&{
        let mut m = m.clone();
        m["role"] = json!("assistant");
        m
    })
    .map_err(|e| e.message)?;
    let text = msg.texts().collect::<String>();
    Ok(ChatResponse {
        text: if text.is_empty() { s(m, "refusal").unwrap_or_default() } else { text },
        reasoning: msg
            .content
            .iter()
            .find_map(|p| if let Part::Thinking { text, .. } = p { Some(text.clone()) } else { None })
            .unwrap_or_default(),
        thinking: vec![],
        finish: if msg.tool_calls.is_empty() { finish(c["finish_reason"].as_str().unwrap_or("stop")) } else { FinishReason::ToolCalls },
        tool_calls: msg.tool_calls,
        usage: parse_usage(&v["usage"]),
    })
}

fn usage_json(u: &Usage) -> Value {
    json!({
        "prompt_tokens": u.input, "completion_tokens": u.output, "total_tokens": u.total(),
        "prompt_tokens_details": {"cached_tokens": u.cached_input},
        "completion_tokens_details": {"reasoning_tokens": u.reasoning}
    })
}

pub fn build_response(r: &ChatResponse, id: &str, model: &str, created: i64) -> Value {
    let mut m = json!({"role":"assistant","content": if r.text.is_empty() && !r.tool_calls.is_empty() { Value::Null } else { json!(r.text) }, "refusal": null});
    if !r.reasoning.is_empty() {
        m["reasoning_content"] = json!(r.reasoning);
    }
    if !r.tool_calls.is_empty() {
        m["tool_calls"] = r.tool_calls.iter().map(call_json).collect();
    }
    let mut o = json!({
        "id": id, "object": "chat.completion", "created": created, "model": model,
        "choices": [{"index": 0, "message": m, "logprobs": null, "finish_reason": r.finish.openai()}]
    });
    if let Some(u) = &r.usage {
        o["usage"] = usage_json(u);
    }
    o
}

#[derive(Default)]
pub struct ChatDecoder {
    tools: ToolSlots,
    finish: Option<FinishReason>,
    done: bool,
}

impl Decoder for ChatDecoder {
    fn frame(&mut self, f: &Frame, out: &mut Vec<StreamEvent>) -> Result<(), String> {
        if self.done {
            return Ok(());
        }
        if f.data.trim() == "[DONE]" {
            self.tools.close_all(out);
            if self.finish.is_none() {
                return Err("stream ended without a finish reason".into());
            }
            self.done = true;
            return Ok(());
        }
        let v: Value = serde_json::from_str(&f.data).map_err(|e| format!("invalid JSON chunk: {e}"))?;
        if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
            return Err(format!("provider error in stream: {}", e["message"].as_str().unwrap_or("unknown")));
        }
        if let Some(u) = parse_usage(&v["usage"]) {
            out.push(StreamEvent::Usage(u));
        }
        let Some(c) = v["choices"].get(0) else { return Ok(()) };
        let d = &c["delta"];
        // Ignore duplicate completion chunks that some servers emit.
        if self.finish.is_some() {
            return Ok(());
        }
        for k in ["reasoning_content", "reasoning"] {
            if let Some(t) = d[k].as_str().filter(|t| !t.is_empty()) {
                out.push(StreamEvent::ReasoningDelta(t.into()));
                break;
            }
        }
        for k in ["content", "refusal"] {
            if let Some(t) = d[k].as_str().filter(|t| !t.is_empty()) {
                out.push(StreamEvent::TextDelta(t.into()));
            }
        }
        for (pos, t) in d["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let key = t["index"].as_u64().unwrap_or(pos as u64);
            let name = t["function"]["name"].as_str().filter(|n| !n.is_empty());
            let id = t["id"].as_str().filter(|n| !n.is_empty());
            let i = match (self.tools.find(key), name) {
                (Some(i), _) => i,
                (None, Some(name)) => {
                    self.tools.close_all(out);
                    let index = self.tools.open(key);
                    out.push(StreamEvent::ToolStart {
                        index,
                        id: id.map_or_else(|| new_id("call"), String::from),
                        name: name.into(),
                        signature: t.pointer("/extra_content/google/thought_signature").and_then(|v| v.as_str().map(String::from)),
                    });
                    index
                }
                (None, None) => return Err("tool-call arguments arrived before the tool name".into()),
            };
            if let Some(a) = t["function"]["arguments"].as_str().filter(|a| !a.is_empty()) {
                out.push(StreamEvent::ToolArgs { index: i, delta: a.into() });
            }
        }
        if let Some(r) = c["finish_reason"].as_str() {
            self.tools.close_all(out);
            let r = if self.tools.any() { FinishReason::ToolCalls } else { finish(r) };
            self.finish = Some(r);
            out.push(StreamEvent::Finish(r));
        }
        Ok(())
    }
    fn finished(&self) -> bool {
        // [DONE] may be missing; a finish reason is what proves completeness.
        self.done || self.finish.is_some()
    }
}

pub struct ChatEncoder {
    id: String,
    model: String,
    created: i64,
    include_usage: bool,
    started: bool,
    usage: Option<Usage>,
}
impl ChatEncoder {
    pub fn new(id: String, model: String, created: i64, include_usage: bool) -> Self {
        Self { id, model, created, include_usage, started: false, usage: None }
    }
    fn chunk(&self, delta: Value, finish: Option<&str>, out: &mut String) {
        push_sse(
            out,
            None,
            &json!({"id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
                "choices": [{"index": 0, "delta": delta, "logprobs": null, "finish_reason": finish}]}),
        );
    }
}
impl Encoder for ChatEncoder {
    fn event(&mut self, ev: &StreamEvent, out: &mut String) {
        if !std::mem::replace(&mut self.started, true) && !matches!(ev, StreamEvent::Error(_)) {
            self.chunk(json!({"role":"assistant","content":""}), None, out);
        }
        match ev {
            StreamEvent::TextDelta(t) => self.chunk(json!({ "content": t }), None, out),
            StreamEvent::ReasoningDelta(t) => self.chunk(json!({ "reasoning_content": t }), None, out),
            StreamEvent::ToolStart { index, id, name, signature } => {
                let mut c = json!({"index": index, "id": id, "type": "function", "function": {"name": name, "arguments": ""}});
                if let Some(s) = signature {
                    c["extra_content"] = json!({"google":{"thought_signature": s}});
                }
                self.chunk(json!({ "tool_calls": [c] }), None, out)
            }
            StreamEvent::ToolArgs { index, delta } => {
                self.chunk(json!({"tool_calls":[{"index":index,"function":{"arguments":delta}}]}), None, out)
            }
            StreamEvent::Usage(u) => self.usage.get_or_insert_with(Usage::default).merge(u),
            StreamEvent::Finish(f) => self.chunk(json!({}), Some(f.openai()), out),
            StreamEvent::Error(e) => push_sse(out, None, &e.body(&self.id)),
            StreamEvent::ReasoningSignature(_) | StreamEvent::ToolEnd { .. } | StreamEvent::Warning(_) => {}
        }
    }
    fn end(&mut self, out: &mut String) {
        if self.include_usage {
            let u = self.usage.unwrap_or_default();
            push_sse(
                out,
                None,
                &json!({"id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model, "choices": [], "usage": usage_json(&u)}),
            );
        }
        out.push_str("data: [DONE]\n\n");
    }
}
