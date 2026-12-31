//! Anthropic Messages API (version 2023-06-01).

use super::*;
use serde_json::json;
use sluice_core::*;

/// Marks an opaque redacted_thinking payload inside `Part::Thinking`.
const REDACTED: &str = "redacted:";

pub fn parse_request(v: Value) -> Result<ChatRequest, GatewayError> {
    let Value::Object(mut m) = v else { return Err(bad("request body must be a JSON object")) };
    let mut r =
        ChatRequest { model: take(&mut m, "model").and_then(|v| v.as_str().map(String::from)).unwrap_or_default(), ..Default::default() };
    match take(&mut m, "system") {
        Some(Value::String(t)) => r.messages.push(Message::text(Role::System, t)),
        Some(Value::Array(a)) => {
            for b in &a {
                let mut x = Message::text(Role::System, s(b, "text").ok_or_else(|| bad("system blocks must be text"))?);
                x.cache_breakpoint = b.get("cache_control").is_some();
                r.messages.push(x);
            }
        }
        _ => {}
    }
    let msgs = take(&mut m, "messages").ok_or_else(|| bad("messages is required"))?;
    for (i, msg) in msgs.as_array().ok_or_else(|| bad("messages must be an array"))?.iter().enumerate() {
        parse_message(msg, &mut r.messages).map_err(|e| GatewayError::new(e.kind, format!("messages[{i}]: {}", e.message)))?;
    }
    for t in take(&mut m, "tools").as_ref().and_then(|t| t.as_array()).into_iter().flatten() {
        if t.get("type").is_some_and(|x| x != "custom") {
            return Err(GatewayError::new(ErrorKind::UnsupportedFeature, format!("server tool {} is not supported", t["type"])));
        }
        r.tools.push(ToolDef {
            name: s(t, "name").ok_or_else(|| bad("tool without a name"))?,
            description: s(t, "description"),
            parameters: t.get("input_schema").cloned().ok_or_else(|| bad("tool without input_schema"))?,
            strict: t["strict"].as_bool(),
        });
    }
    if let Some(c) = take(&mut m, "tool_choice") {
        r.tool_choice = Some(match c["type"].as_str() {
            Some("auto") => ToolChoice::Auto,
            Some("any") => ToolChoice::Required,
            Some("none") => ToolChoice::None,
            Some("tool") => ToolChoice::Named(s(&c, "name").ok_or_else(|| bad("tool_choice.name is required"))?),
            _ => return Err(bad("unsupported tool_choice")),
        });
        if c["disable_parallel_tool_use"] == true {
            r.parallel_tool_calls = Some(false);
        }
    }
    r.max_output_tokens =
        Some(take(&mut m, "max_tokens").and_then(|v| v.as_u64()).filter(|n| *n > 0).ok_or_else(|| bad("max_tokens is required"))?);
    r.temperature = take(&mut m, "temperature").and_then(|v| v.as_f64());
    r.top_p = take(&mut m, "top_p").and_then(|v| v.as_f64());
    r.stop = take(&mut m, "stop_sequences").and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    r.stream = take(&mut m, "stream").and_then(|v| v.as_bool()).unwrap_or(false);
    r.include_usage = true;
    if let Some(oc) = take(&mut m, "output_config") {
        r.reasoning_effort = s(&oc, "effort");
        if oc["format"]["type"] == "json_schema" {
            r.response_format =
                ResponseFormat::JsonSchema { name: "response".into(), schema: oc["format"]["schema"].clone(), strict: true };
        }
    }
    // `thinking` stays in extra: only the Anthropic adapter understands it.
    m.retain(|_, v| !v.is_null());
    service_tier(&mut m)?;
    r.extra = m;
    Ok(r)
}

fn parse_message(v: &Value, out: &mut Vec<Message>) -> Result<(), GatewayError> {
    let role = match v["role"].as_str() {
        Some("user") => Role::User,
        Some("assistant") => Role::Assistant,
        Some("system") => Role::System,
        other => return Err(bad(format!("unsupported role {other:?}"))),
    };
    let mut m = Message::text(role, "");
    m.content.clear();
    let blocks = match &v["content"] {
        Value::String(t) => vec![json!({"type":"text","text":t})],
        Value::Array(a) => a.clone(),
        _ => return Err(bad("content must be a string or an array")),
    };
    for b in &blocks {
        let cached = b.get("cache_control").is_some_and(|c| !c.is_null());
        match b["type"].as_str() {
            Some("text") => m.content.push(Part::Text { text: s(b, "text").unwrap_or_default() }),
            Some("image") => m.content.push(image(b)?),
            Some("thinking") => m.content.push(Part::Thinking { text: s(b, "thinking").unwrap_or_default(), signature: s(b, "signature") }),
            Some("redacted_thinking") => m
                .content
                .push(Part::Thinking { text: String::new(), signature: Some(format!("{REDACTED}{}", s(b, "data").unwrap_or_default())) }),
            Some("tool_use") => m.tool_calls.push(ToolCall {
                id: s(b, "id").ok_or_else(|| bad("tool_use without id"))?,
                name: s(b, "name").ok_or_else(|| bad("tool_use without name"))?,
                arguments: b["input"].to_string(),
                signature: None,
            }),
            Some("tool_result") => {
                let mut t = Message::tool_result(
                    s(b, "tool_use_id").ok_or_else(|| bad("tool_result without tool_use_id"))?,
                    "",
                    b["is_error"] == true,
                );
                t.content.clear();
                t.cache_breakpoint = cached;
                match &b["content"] {
                    Value::String(x) => t.content.push(Part::Text { text: x.clone() }),
                    Value::Array(a) => {
                        for p in a {
                            t.content.push(match p["type"].as_str() {
                                Some("text") => Part::Text { text: s(p, "text").unwrap_or_default() },
                                Some("image") => image(p)?,
                                other => {
                                    return Err(GatewayError::new(
                                        ErrorKind::UnsupportedFeature,
                                        format!("tool result block {other:?} is not supported"),
                                    ));
                                }
                            });
                        }
                    }
                    _ => {}
                }
                out.push(t);
                continue;
            }
            other => return Err(GatewayError::new(ErrorKind::UnsupportedFeature, format!("content block {other:?} is not supported"))),
        }
        m.cache_breakpoint |= cached;
    }
    if !m.content.is_empty() || !m.tool_calls.is_empty() {
        out.push(m);
    }
    Ok(())
}

fn image(b: &Value) -> Result<Part, GatewayError> {
    let src = &b["source"];
    let url = match src["type"].as_str() {
        Some("base64") => {
            format!("data:{};base64,{}", src["media_type"].as_str().unwrap_or("image/png"), src["data"].as_str().unwrap_or_default())
        }
        Some("url") => s(src, "url").ok_or_else(|| bad("image url missing"))?,
        _ => return Err(GatewayError::new(ErrorKind::UnsupportedFeature, "unsupported image source")),
    };
    Ok(Part::Image { url, detail: None })
}

fn part_json(p: &Part) -> Option<Value> {
    Some(match p {
        // The API rejects empty text blocks.
        Part::Text { text } if text.is_empty() => return None,
        Part::Text { text } => json!({"type":"text","text":text}),
        Part::Image { url, .. } => match data_uri(url) {
            Some((mt, d)) => json!({"type":"image","source":{"type":"base64","media_type":mt,"data":d}}),
            None => json!({"type":"image","source":{"type":"url","url":url}}),
        },
        Part::Thinking { signature: Some(sig), text } => match sig.strip_prefix(REDACTED) {
            Some(d) => json!({"type":"redacted_thinking","data":d}),
            None => json!({"type":"thinking","thinking":text,"signature":sig}),
        },
        // Unsigned reasoning came from another provider and would be rejected.
        Part::Thinking { signature: None, .. } | Part::Audio { .. } => return None,
    })
}

pub fn build_request(r: &ChatRequest, model: &str, stream: bool, max_output: u64) -> Value {
    let mut o: Map<String, Value> = r
        .extra
        .iter()
        .filter(|(k, _)| ["thinking", "top_k", "metadata"].contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    o.insert("model".into(), json!(model));
    o.insert("max_tokens".into(), json!(max_output));
    let cc = |v: &mut Value, on: bool| {
        if on {
            v["cache_control"] = json!({"type":"ephemeral"});
        }
    };
    let system: Vec<Value> = r
        .messages
        .iter()
        .filter(|m| m.is_instruction() && !m.joined_text().is_empty())
        .map(|m| {
            let mut b = json!({"type":"text","text":m.joined_text()});
            cc(&mut b, m.cache_breakpoint);
            b
        })
        .collect();
    if !system.is_empty() {
        o.insert("system".into(), system.into());
    }
    // Consecutive same-role messages merge; tool results travel as user blocks.
    let mut msgs: Vec<(&str, Vec<Value>)> = vec![];
    for m in r.messages.iter().filter(|m| !m.is_instruction()) {
        let mut blocks: Vec<Value> = m.content.iter().filter_map(part_json).collect();
        let role = if m.role == Role::Assistant { "assistant" } else { "user" };
        if m.role == Role::Tool {
            let mut b = json!({"type":"tool_result","tool_use_id":m.tool_call_id,"content":blocks});
            if m.is_error {
                b["is_error"] = json!(true);
            }
            blocks = vec![b];
        }
        blocks.extend(m.tool_calls.iter().map(|t| json!({"type":"tool_use","id":t.id,"name":t.name,"input":parse_obj(&t.arguments)})));
        if let Some(l) = blocks.last_mut() {
            cc(l, m.cache_breakpoint);
        }
        match msgs.last_mut() {
            Some((r, b)) if *r == role => b.extend(blocks),
            _ if blocks.is_empty() => {}
            _ => msgs.push((role, blocks)),
        }
    }
    o.insert("messages".into(), msgs.into_iter().map(|(r, b)| json!({"role":r,"content":b})).collect());
    if !r.tools.is_empty() {
        let tools = r.tools.iter().map(|t| {
            let mut v = json!({"name":t.name,"input_schema":t.parameters});
            if let Some(d) = &t.description {
                v["description"] = json!(d);
            }
            if t.strict == Some(true) {
                v["strict"] = json!(true);
            }
            v
        });
        o.insert("tools".into(), tools.collect());
        let mut c = match &r.tool_choice {
            Some(ToolChoice::None) => json!({"type":"none"}),
            Some(ToolChoice::Required) => json!({"type":"any"}),
            Some(ToolChoice::Named(n)) => json!({"type":"tool","name":n}),
            _ => json!({"type":"auto"}),
        };
        if r.parallel_tool_calls == Some(false) && r.tool_choice != Some(ToolChoice::None) {
            c["disable_parallel_tool_use"] = json!(true);
        }
        if r.tool_choice.is_some() || r.parallel_tool_calls == Some(false) {
            o.insert("tool_choice".into(), c);
        }
    }
    let mut oc = Map::new();
    if let Some(e) = &r.reasoning_effort {
        // "none" and "minimal" have no Anthropic counterpart; low is closest.
        let e = if e == "none" || e == "minimal" { "low" } else { e };
        oc.insert("effort".into(), json!(e));
        if r.reasoning_effort.as_deref() != Some("none") {
            o.entry("thinking").or_insert_with(|| json!({"type":"adaptive"}));
        }
    }
    if let ResponseFormat::JsonSchema { schema, .. } = &r.response_format {
        oc.insert("format".into(), json!({"type":"json_schema","schema":schema}));
    }
    if !oc.is_empty() {
        o.insert("output_config".into(), oc.into());
    }
    if let Some(t) = r.temperature {
        o.insert("temperature".into(), json!(t));
    }
    if let Some(t) = r.top_p {
        o.insert("top_p".into(), json!(t));
    }
    if !r.stop.is_empty() {
        o.insert("stop_sequences".into(), json!(r.stop));
    }
    if stream {
        o.insert("stream".into(), json!(true));
    }
    Value::Object(o)
}

/// Anthropic reports cached tokens outside `input_tokens`; the canonical form
/// includes them.
fn parse_usage(u: &Value) -> Option<Usage> {
    u.is_object().then(|| {
        let (r, w) = (n(u, "cache_read_input_tokens"), n(u, "cache_creation_input_tokens"));
        Usage {
            input: n(u, "input_tokens") + r + w,
            output: n(u, "output_tokens"),
            cached_input: r,
            cache_write: w,
            reasoning: n(&u["output_tokens_details"], "thinking_tokens"),
        }
    })
}
fn usage_json(u: &Usage) -> Value {
    json!({"input_tokens": u.input.saturating_sub(u.cached_input + u.cache_write), "output_tokens": u.output,
        "cache_read_input_tokens": u.cached_input, "cache_creation_input_tokens": u.cache_write})
}
fn finish(v: &str) -> FinishReason {
    match v {
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        "tool_use" => FinishReason::ToolCalls,
        "refusal" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

pub fn parse_response(v: &Value) -> Result<ChatResponse, String> {
    let mut a = Aggregator::default();
    for b in v["content"].as_array().ok_or("response has no content")? {
        match b["type"].as_str() {
            Some("text") => a.text.push_str(b["text"].as_str().unwrap_or_default()),
            Some("thinking") => {
                a.push(&StreamEvent::ReasoningDelta(s(b, "thinking").unwrap_or_default()));
                a.push(&StreamEvent::ReasoningSignature(s(b, "signature").unwrap_or_default()));
            }
            Some("redacted_thinking") => {
                a.push(&StreamEvent::ReasoningSignature(format!("{REDACTED}{}", s(b, "data").unwrap_or_default())))
            }
            Some("tool_use") => a.tools.push(ToolCall {
                id: s(b, "id").ok_or("tool_use without id")?,
                name: s(b, "name").ok_or("tool_use without name")?,
                arguments: b["input"].to_string(),
                signature: None,
            }),
            _ => {}
        }
    }
    a.finish = Some(finish(v["stop_reason"].as_str().ok_or("response has no stop_reason")?));
    a.usage = parse_usage(&v["usage"]);
    Ok(a.finish())
}

pub fn build_response(r: &ChatResponse, id: &str, model: &str) -> Value {
    let mut c: Vec<Value> = r.thinking.iter().filter_map(part_json).collect();
    if !r.text.is_empty() {
        c.push(json!({"type":"text","text":r.text}));
    }
    c.extend(r.tool_calls.iter().map(|t| json!({"type":"tool_use","id":t.id,"name":t.name,"input":parse_obj(&t.arguments)})));
    json!({"id": id, "type":"message", "role":"assistant", "model": model, "content": c, "stop_reason": r.finish.anthropic(), "stop_sequence": null,
        "usage": usage_json(&r.usage.unwrap_or_default())})
}

#[derive(Default)]
pub struct MessagesDecoder {
    tools: ToolSlots,
    usage: Usage,
    done: bool,
}
impl Decoder for MessagesDecoder {
    fn frame(&mut self, f: &Frame, out: &mut Vec<StreamEvent>) -> Result<(), String> {
        let v: Value = serde_json::from_str(&f.data).map_err(|e| format!("invalid JSON event: {e}"))?;
        let idx = n(&v, "index");
        match v["type"].as_str().unwrap_or_default() {
            "message_start" => self.usage = parse_usage(&v["message"]["usage"]).unwrap_or_default(),
            "content_block_start" => match v["content_block"]["type"].as_str() {
                Some("tool_use") => {
                    let index = self.tools.open(idx);
                    let b = &v["content_block"];
                    out.push(StreamEvent::ToolStart {
                        index,
                        id: s(b, "id").ok_or("tool_use without id")?,
                        name: s(b, "name").ok_or("tool_use without name")?,
                        signature: None,
                    });
                }
                Some("redacted_thinking") => {
                    out.push(StreamEvent::ReasoningSignature(format!("{REDACTED}{}", s(&v["content_block"], "data").unwrap_or_default())))
                }
                _ => {}
            },
            "content_block_delta" => {
                let d = &v["delta"];
                match d["type"].as_str() {
                    Some("text_delta") => out.push(StreamEvent::TextDelta(s(d, "text").unwrap_or_default())),
                    Some("thinking_delta") => out.push(StreamEvent::ReasoningDelta(s(d, "thinking").unwrap_or_default())),
                    Some("signature_delta") => out.push(StreamEvent::ReasoningSignature(s(d, "signature").unwrap_or_default())),
                    Some("input_json_delta") => {
                        let index = self.tools.find(idx).ok_or("tool arguments for an unknown block")?;
                        out.push(StreamEvent::ToolArgs { index, delta: s(d, "partial_json").unwrap_or_default() });
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(i) = self.tools.find(idx) {
                    self.tools.close(i, out);
                }
            }
            "message_delta" => {
                // Totals here are cumulative; input counts may be repeated or absent.
                if let Some(u) = parse_usage(&v["usage"]) {
                    self.usage.merge(&u);
                }
                out.push(StreamEvent::Usage(self.usage));
                if let Some(r) = v["delta"]["stop_reason"].as_str() {
                    out.push(StreamEvent::Finish(finish(r)));
                }
            }
            "message_stop" => self.done = true,
            "error" => {
                return Err(format!(
                    "{}: {}",
                    v["error"]["type"].as_str().unwrap_or("error"),
                    v["error"]["message"].as_str().unwrap_or("")
                ));
            }
            _ => {}
        }
        Ok(())
    }
    fn finished(&self) -> bool {
        self.done
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Block {
    None,
    Text,
    Thinking,
    Tool,
}
pub struct MessagesEncoder {
    id: String,
    model: String,
    input_estimate: u64,
    started: bool,
    open: Block,
    index: usize,
    usage: Usage,
    finish: FinishReason,
}
impl MessagesEncoder {
    pub fn new(id: String, model: String, input_estimate: u64) -> Self {
        Self { id, model, input_estimate, started: false, open: Block::None, index: 0, usage: Usage::default(), finish: FinishReason::Stop }
    }
    fn close(&mut self, out: &mut String) {
        if self.open != Block::None {
            push_sse(out, Some("content_block_stop"), &json!({"type":"content_block_stop","index":self.index}));
            self.index += 1;
            self.open = Block::None;
        }
    }
    fn block(&mut self, kind: Block, start: Value, out: &mut String) {
        if self.open != kind || kind == Block::Tool {
            self.close(out);
            push_sse(out, Some("content_block_start"), &json!({"type":"content_block_start","index":self.index,"content_block":start}));
            self.open = kind;
        }
    }
    fn delta(&self, d: Value, out: &mut String) {
        push_sse(out, Some("content_block_delta"), &json!({"type":"content_block_delta","index":self.index,"delta":d}));
    }
}
impl Encoder for MessagesEncoder {
    fn event(&mut self, ev: &StreamEvent, out: &mut String) {
        if !std::mem::replace(&mut self.started, true) && !matches!(ev, StreamEvent::Error(_)) {
            let u = Usage { input: self.input_estimate, ..Default::default() };
            push_sse(
                out,
                Some("message_start"),
                &json!({"type":"message_start","message":{"id":self.id,"type":"message","role":"assistant","model":self.model,"content":[],
                    "stop_reason":null,"stop_sequence":null,"usage":usage_json(&u)}}),
            );
        }
        match ev {
            StreamEvent::TextDelta(t) => {
                self.block(Block::Text, json!({"type":"text","text":""}), out);
                self.delta(json!({"type":"text_delta","text":t}), out);
            }
            StreamEvent::ReasoningDelta(t) => {
                self.block(Block::Thinking, json!({"type":"thinking","thinking":"","signature":""}), out);
                self.delta(json!({"type":"thinking_delta","thinking":t}), out);
            }
            StreamEvent::ReasoningSignature(sig) => {
                if let Some(d) = sig.strip_prefix(REDACTED) {
                    self.close(out);
                    self.block(Block::Thinking, json!({"type":"redacted_thinking","data":d}), out);
                } else {
                    self.block(Block::Thinking, json!({"type":"thinking","thinking":"","signature":""}), out);
                    self.delta(json!({"type":"signature_delta","signature":sig}), out);
                }
                self.close(out);
            }
            StreamEvent::ToolStart { id, name, .. } => {
                self.block(Block::Tool, json!({"type":"tool_use","id":id,"name":name,"input":{}}), out)
            }
            StreamEvent::ToolArgs { delta, .. } => self.delta(json!({"type":"input_json_delta","partial_json":delta}), out),
            StreamEvent::ToolEnd { .. } => {
                if self.open == Block::Tool {
                    self.close(out)
                }
            }
            StreamEvent::Usage(u) => self.usage.merge(u),
            StreamEvent::Finish(f) => {
                self.close(out);
                self.finish = *f;
            }
            StreamEvent::Error(e) => push_sse(
                out,
                Some("error"),
                &json!({"type":"error","error":{"type":error_type(e),"message":e.message},"request_id":self.id}),
            ),
            StreamEvent::Warning(_) => {}
        }
    }
    fn end(&mut self, out: &mut String) {
        self.close(out);
        push_sse(
            out,
            Some("message_delta"),
            &json!({"type":"message_delta","delta":{"stop_reason":self.finish.anthropic(),"stop_sequence":null},"usage":usage_json(&self.usage)}),
        );
        push_sse(out, Some("message_stop"), &json!({"type":"message_stop"}));
    }
}

pub fn error_type(e: &GatewayError) -> &'static str {
    match e.kind.status() {
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        504 => "timeout_error",
        503 => "overloaded_error",
        500..=599 => "api_error",
        _ => "invalid_request_error",
    }
}
