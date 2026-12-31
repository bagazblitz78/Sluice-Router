//! OpenAI Responses API, stateless subset (no `previous_response_id`).

use super::*;
use serde_json::json;
use sluice_core::*;

pub fn parse_request(v: Value) -> Result<ChatRequest, GatewayError> {
    let Value::Object(mut m) = v else { return Err(bad("request body must be a JSON object")) };
    let mut r = ChatRequest {
        model: take(&mut m, "model").and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
        include_usage: true,
        ..Default::default()
    };
    for k in ["previous_response_id", "conversation", "prompt", "background", "max_tool_calls", "top_logprobs"] {
        if take(&mut m, k).is_some_and(|v| v != false && v != 0) {
            return Err(GatewayError::new(
                ErrorKind::UnsupportedFeature,
                format!("{k} is not supported; send the full input with each request"),
            ));
        }
    }
    if let Some(t) = take(&mut m, "instructions") {
        r.messages.push(Message::text(Role::System, t.as_str().ok_or_else(|| bad("instructions must be a string"))?));
    }
    match take(&mut m, "input").ok_or_else(|| bad("input is required"))? {
        Value::String(t) => r.messages.push(Message::text(Role::User, t)),
        Value::Array(items) => {
            for i in &items {
                item(i, &mut r.messages)?;
            }
        }
        _ => return Err(bad("input must be a string or an array")),
    }
    for t in take(&mut m, "tools").as_ref().and_then(|t| t.as_array()).into_iter().flatten() {
        if t["type"] != "function" {
            return Err(GatewayError::new(ErrorKind::UnsupportedFeature, format!("tool type {} is not supported", t["type"])));
        }
        r.tools.push(ToolDef {
            name: s(t, "name").ok_or_else(|| bad("tool without a name"))?,
            description: s(t, "description"),
            parameters: t.get("parameters").filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({"type":"object","properties":{}})),
            strict: t["strict"].as_bool(),
        });
    }
    r.tool_choice = match take(&mut m, "tool_choice") {
        None => None,
        Some(Value::String(c)) if c == "auto" => Some(ToolChoice::Auto),
        Some(Value::String(c)) if c == "none" => Some(ToolChoice::None),
        Some(Value::String(c)) if c == "required" => Some(ToolChoice::Required),
        Some(o) => Some(ToolChoice::Named(s(&o, "name").ok_or_else(|| bad("unsupported tool_choice"))?)),
    };
    r.parallel_tool_calls = take(&mut m, "parallel_tool_calls").and_then(|v| v.as_bool());
    r.max_output_tokens = take(&mut m, "max_output_tokens").and_then(|v| v.as_u64());
    r.temperature = take(&mut m, "temperature").and_then(|v| v.as_f64());
    r.top_p = take(&mut m, "top_p").and_then(|v| v.as_f64());
    r.stream = take(&mut m, "stream").and_then(|v| v.as_bool()).unwrap_or(false);
    r.reasoning_effort = take(&mut m, "reasoning").and_then(|v| s(&v, "effort"));
    if let Some(t) = take(&mut m, "text") {
        let f = &t["format"];
        r.response_format = match f["type"].as_str() {
            Some("json_object") => ResponseFormat::JsonObject,
            Some("json_schema") => ResponseFormat::JsonSchema {
                name: s(f, "name").unwrap_or_else(|| "response".into()),
                schema: f["schema"].clone(),
                strict: f["strict"].as_bool().unwrap_or(false),
            },
            _ => ResponseFormat::Text,
        };
    }
    // Only affect storage or echoing, never generation.
    for k in ["include", "truncation", "stream_options"] {
        m.remove(k);
    }
    m.retain(|_, v| !v.is_null());
    service_tier(&mut m)?;
    r.extra = m;
    Ok(r)
}

fn item(i: &Value, out: &mut Vec<Message>) -> Result<(), GatewayError> {
    match i["type"].as_str().unwrap_or("message") {
        "message" => {
            let role: Role = serde_json::from_value(i["role"].clone()).map_err(|_| bad("unsupported role"))?;
            let mut m = Message::text(role, "");
            m.content = match &i["content"] {
                Value::String(t) => vec![Part::Text { text: t.clone() }],
                Value::Array(a) => a
                    .iter()
                    .map(|p| match p["type"].as_str() {
                        Some("input_text" | "output_text" | "text") => Ok(Part::Text { text: s(p, "text").unwrap_or_default() }),
                        Some("refusal") => Ok(Part::Text { text: s(p, "refusal").unwrap_or_default() }),
                        Some("input_image") if p["image_url"].is_string() => {
                            Ok(Part::Image { url: s(p, "image_url").unwrap_or_default(), detail: s(p, "detail") })
                        }
                        other => Err(GatewayError::new(ErrorKind::UnsupportedFeature, format!("content part {other:?} is not supported"))),
                    })
                    .collect::<Result<_, _>>()?,
                _ => return Err(bad("message content is required")),
            };
            out.push(m);
        }
        "function_call" => {
            let call = ToolCall {
                id: s(i, "call_id").ok_or_else(|| bad("function_call without call_id"))?,
                name: s(i, "name").ok_or_else(|| bad("function_call without name"))?,
                arguments: s(i, "arguments").unwrap_or_default(),
                signature: None,
            };
            match out.last_mut().filter(|m| m.role == Role::Assistant) {
                Some(m) => m.tool_calls.push(call),
                None => {
                    let mut m = Message::text(Role::Assistant, "");
                    m.content.clear();
                    m.tool_calls.push(call);
                    out.push(m);
                }
            }
        }
        "function_call_output" => {
            let text = match &i["output"] {
                Value::String(t) => t.clone(),
                Value::Array(a) => a.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
                v => v.to_string(),
            };
            out.push(Message::tool_result(s(i, "call_id").ok_or_else(|| bad("function_call_output without call_id"))?, text, false));
        }
        // Reasoning items are optional context; other models cannot decrypt them.
        "reasoning" => {}
        other => return Err(GatewayError::new(ErrorKind::UnsupportedFeature, format!("input item {other:?} is not supported"))),
    }
    Ok(())
}

pub fn build_request(r: &ChatRequest, model: &str, stream: bool, max_output: u64) -> Value {
    let mut input: Vec<Value> = vec![];
    for m in &r.messages {
        if m.role == Role::Tool {
            input.push(json!({"type":"function_call_output","call_id":m.tool_call_id,"output":m.joined_text()}));
            continue;
        }
        let text = if m.role == Role::Assistant { "output_text" } else { "input_text" };
        let parts: Vec<Value> = m
            .content
            .iter()
            .filter_map(|p| match p {
                Part::Text { text: t } if !t.is_empty() => Some(json!({"type":text,"text":t})),
                Part::Image { url, detail } => {
                    Some(json!({"type":"input_image","image_url":url,"detail":detail.as_deref().unwrap_or("auto")}))
                }
                _ => None,
            })
            .collect();
        if !parts.is_empty() {
            input.push(json!({"type":"message","role":m.role,"content":parts}));
        }
        input.extend(m.tool_calls.iter().map(|t| json!({"type":"function_call","call_id":t.id,"name":t.name,"arguments":t.arguments})));
    }
    let mut o = json!({"model":model,"input":input,"max_output_tokens":max_output,"store":false});
    for (k, v) in &r.extra {
        if k != "store" {
            o[k] = v.clone();
        }
    }
    if !r.tools.is_empty() {
        o["tools"] = r
            .tools
            .iter()
            .map(|t| json!({"type":"function","name":t.name,"description":t.description,"parameters":t.parameters,"strict":t.strict.unwrap_or(false)}))
            .collect();
        if let Some(c) = &r.tool_choice {
            o["tool_choice"] = match c {
                ToolChoice::Auto => json!("auto"),
                ToolChoice::None => json!("none"),
                ToolChoice::Required => json!("required"),
                ToolChoice::Named(n) => json!({"type":"function","name":n}),
            };
        }
        if let Some(p) = r.parallel_tool_calls {
            o["parallel_tool_calls"] = json!(p);
        }
    }
    match &r.response_format {
        ResponseFormat::Text => {}
        ResponseFormat::JsonObject => o["text"] = json!({"format":{"type":"json_object"}}),
        ResponseFormat::JsonSchema { name, schema, strict } => {
            o["text"] = json!({"format":{"type":"json_schema","name":name,"schema":schema,"strict":strict}})
        }
    }
    for (k, v) in [("temperature", r.temperature), ("top_p", r.top_p)] {
        if let Some(v) = v {
            o[k] = json!(v);
        }
    }
    if let Some(e) = &r.reasoning_effort {
        o["reasoning"] = json!({ "effort": e });
    }
    if stream {
        o["stream"] = json!(true);
    }
    o
}

fn parse_usage(u: &Value) -> Option<Usage> {
    u.is_object().then(|| Usage {
        input: n(u, "input_tokens"),
        output: n(u, "output_tokens"),
        cached_input: n(&u["input_tokens_details"], "cached_tokens"),
        cache_write: 0,
        reasoning: n(&u["output_tokens_details"], "reasoning_tokens"),
    })
}
fn usage_json(u: &Usage) -> Value {
    json!({"input_tokens":u.input,"input_tokens_details":{"cached_tokens":u.cached_input},"output_tokens":u.output,
        "output_tokens_details":{"reasoning_tokens":u.reasoning},"total_tokens":u.total()})
}
fn finish_of(v: &Value, tools: bool) -> Result<FinishReason, String> {
    Ok(match v["status"].as_str() {
        Some("completed") if tools => FinishReason::ToolCalls,
        Some("completed") => FinishReason::Stop,
        Some("incomplete") if v["incomplete_details"]["reason"] == "content_filter" => FinishReason::ContentFilter,
        Some("incomplete") => FinishReason::Length,
        other => return Err(format!("response status {other:?}: {}", v["error"]["message"].as_str().unwrap_or("no detail"))),
    })
}

pub fn parse_response(v: &Value) -> Result<ChatResponse, String> {
    let mut a = Aggregator::default();
    for i in v["output"].as_array().ok_or("response has no output")? {
        match i["type"].as_str() {
            Some("message") => {
                for p in i["content"].as_array().into_iter().flatten() {
                    a.text.push_str(p["text"].as_str().or(p["refusal"].as_str()).unwrap_or_default());
                }
            }
            Some("function_call") => a.tools.push(ToolCall {
                id: s(i, "call_id").ok_or("function_call without call_id")?,
                name: s(i, "name").ok_or("function_call without name")?,
                arguments: s(i, "arguments").unwrap_or_default(),
                signature: None,
            }),
            Some("reasoning") => {
                for p in i["summary"].as_array().into_iter().flatten() {
                    a.push(&StreamEvent::ReasoningDelta(s(p, "text").unwrap_or_default()));
                }
            }
            _ => {}
        }
    }
    a.finish = Some(finish_of(v, !a.tools.is_empty())?);
    a.usage = parse_usage(&v["usage"]);
    Ok(a.finish())
}

fn message_item(id: &str, text: &str, status: &str) -> Value {
    json!({"type":"message","id":format!("msg_{id}"),"status":status,"role":"assistant","content":[{"type":"output_text","text":text,"annotations":[]}]})
}
fn call_item(id: &str, t: &ToolCall, status: &str) -> Value {
    json!({"type":"function_call","id":format!("fc_{id}"),"call_id":t.id,"name":t.name,"arguments":t.arguments,"status":status})
}
fn envelope(
    id: &str,
    model: &str,
    created: i64,
    status: &str,
    output: Vec<Value>,
    usage: Option<&Usage>,
    finish: Option<FinishReason>,
) -> Value {
    let reason = match finish {
        Some(FinishReason::Length) => json!({"reason":"max_output_tokens"}),
        Some(FinishReason::ContentFilter) => json!({"reason":"content_filter"}),
        _ => Value::Null,
    };
    json!({"id":id,"object":"response","created_at":created,"status": if reason.is_null() { status } else { "incomplete" },"error":null,
        "incomplete_details":reason,"model":model,"output":output,"parallel_tool_calls":true,"store":false,"usage":usage.map(usage_json)})
}

pub fn build_response(r: &ChatResponse, id: &str, model: &str, created: i64) -> Value {
    let mut out = vec![];
    if !r.text.is_empty() {
        out.push(message_item(id, &r.text, "completed"));
    }
    out.extend(r.tool_calls.iter().enumerate().map(|(i, t)| call_item(&format!("{id}_{i}"), t, "completed")));
    envelope(id, model, created, "completed", out, r.usage.as_ref(), Some(r.finish))
}

#[derive(Default)]
pub struct ResponsesDecoder {
    tools: ToolSlots,
    done: bool,
}
impl Decoder for ResponsesDecoder {
    fn frame(&mut self, f: &Frame, out: &mut Vec<StreamEvent>) -> Result<(), String> {
        if self.done || f.data.trim() == "[DONE]" {
            return Ok(());
        }
        let v: Value = serde_json::from_str(&f.data).map_err(|e| format!("invalid JSON event: {e}"))?;
        let idx = n(&v, "output_index");
        match v["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" | "response.refusal.delta" => out.push(StreamEvent::TextDelta(s(&v, "delta").unwrap_or_default())),
            "response.reasoning_summary_text.delta" => out.push(StreamEvent::ReasoningDelta(s(&v, "delta").unwrap_or_default())),
            "response.output_item.added" if v["item"]["type"] == "function_call" => {
                let index = self.tools.open(idx);
                out.push(StreamEvent::ToolStart {
                    index,
                    id: s(&v["item"], "call_id").ok_or("function_call without call_id")?,
                    name: s(&v["item"], "name").ok_or("function_call without name")?,
                    signature: None,
                });
            }
            "response.function_call_arguments.delta" => {
                let index = self.tools.find(idx).ok_or("arguments for an unknown function call")?;
                out.push(StreamEvent::ToolArgs { index, delta: s(&v, "delta").unwrap_or_default() });
            }
            "response.output_item.done" => {
                if let Some(i) = self.tools.find(idx) {
                    self.tools.close(i, out);
                }
            }
            "response.completed" | "response.incomplete" => {
                self.tools.close_all(out);
                if let Some(u) = parse_usage(&v["response"]["usage"]) {
                    out.push(StreamEvent::Usage(u));
                }
                out.push(StreamEvent::Finish(finish_of(&v["response"], self.tools.any())?));
                self.done = true;
            }
            "response.failed" => return Err(finish_of(&v["response"], false).err().unwrap_or_else(|| "response failed".into())),
            "error" => return Err(s(&v, "message").unwrap_or_else(|| "stream error".into())),
            _ => {}
        }
        Ok(())
    }
    fn finished(&self) -> bool {
        self.done
    }
}

pub struct ResponsesEncoder {
    id: String,
    model: String,
    created: i64,
    seq: u64,
    items: Vec<Value>,
    text: Option<String>,
    call: Option<ToolCall>,
    usage: Usage,
    finish: Option<FinishReason>,
}
impl ResponsesEncoder {
    pub fn new(id: String, model: String, created: i64) -> Self {
        Self { id, model, created, seq: 0, items: vec![], text: None, call: None, usage: Usage::default(), finish: None }
    }
    fn emit(&mut self, kind: &str, mut v: Value, out: &mut String) {
        v["type"] = json!(kind);
        v["sequence_number"] = json!(self.seq);
        self.seq += 1;
        push_sse(out, Some(kind), &v);
    }
    fn close(&mut self, out: &mut String) {
        let i = self.items.len();
        if let Some(t) = self.text.take() {
            let item_id = format!("msg_{}_{i}", self.id);
            let part = json!({"type":"output_text","text":t,"annotations":[]});
            self.emit("response.output_text.done", json!({"item_id":item_id,"output_index":i,"content_index":0,"text":t}), out);
            self.emit("response.content_part.done", json!({"item_id":item_id,"output_index":i,"content_index":0,"part":part}), out);
            let item = message_item(&format!("{}_{i}", self.id), &t, "completed");
            self.emit("response.output_item.done", json!({"output_index":i,"item":item}), out);
            self.items.push(item);
        } else if let Some(c) = self.call.take() {
            let item = call_item(&format!("{}_{i}", self.id), &c, "completed");
            self.emit("response.function_call_arguments.done", json!({"item_id":item["id"],"output_index":i,"arguments":c.arguments}), out);
            self.emit("response.output_item.done", json!({"output_index":i,"item":item}), out);
            self.items.push(item);
        }
    }
    fn start(&mut self, out: &mut String) {
        if self.seq == 0 {
            let r = envelope(&self.id, &self.model, self.created, "in_progress", vec![], None, None);
            self.emit("response.created", json!({"response":r.clone()}), out);
            self.emit("response.in_progress", json!({ "response": r }), out);
        }
    }
}
impl Encoder for ResponsesEncoder {
    fn event(&mut self, ev: &StreamEvent, out: &mut String) {
        self.start(out);
        match ev {
            StreamEvent::TextDelta(t) => {
                if self.text.is_none() {
                    self.close(out);
                    let i = self.items.len();
                    let key = format!("{}_{i}", self.id);
                    let mut item = message_item(&key, "", "in_progress");
                    item["content"] = json!([]);
                    self.emit("response.output_item.added", json!({"output_index":i,"item":item}), out);
                    let part = json!({"type":"output_text","text":"","annotations":[]});
                    self.emit(
                        "response.content_part.added",
                        json!({"item_id":format!("msg_{key}"),"output_index":i,"content_index":0,"part":part}),
                        out,
                    );
                    self.text = Some(String::new());
                }
                let i = self.items.len();
                self.emit(
                    "response.output_text.delta",
                    json!({"item_id":format!("msg_{}_{i}", self.id),"output_index":i,"content_index":0,"delta":t}),
                    out,
                );
                if let Some(x) = &mut self.text {
                    x.push_str(t);
                }
            }
            StreamEvent::ToolStart { id, name, .. } => {
                self.close(out);
                let c = ToolCall { id: id.clone(), name: name.clone(), arguments: String::new(), signature: None };
                let i = self.items.len();
                let item = call_item(&format!("{}_{i}", self.id), &c, "in_progress");
                self.emit("response.output_item.added", json!({"output_index":i,"item":item}), out);
                self.call = Some(c);
            }
            StreamEvent::ToolArgs { delta, .. } => {
                let i = self.items.len();
                self.emit(
                    "response.function_call_arguments.delta",
                    json!({"item_id":format!("fc_{}_{i}", self.id),"output_index":i,"delta":delta}),
                    out,
                );
                if let Some(c) = &mut self.call {
                    c.arguments.push_str(delta);
                }
            }
            StreamEvent::ToolEnd { .. } => self.close(out),
            StreamEvent::Usage(u) => self.usage.merge(u),
            StreamEvent::Finish(f) => {
                self.close(out);
                self.finish = Some(*f);
            }
            StreamEvent::Error(e) => {
                let mut r = envelope(&self.id, &self.model, self.created, "failed", self.items.clone(), None, None);
                r["error"] = json!({"code": e.kind.code(), "message": e.message});
                self.emit("response.failed", json!({ "response": r }), out);
            }
            StreamEvent::ReasoningDelta(_) | StreamEvent::ReasoningSignature(_) | StreamEvent::Warning(_) => {}
        }
    }
    fn end(&mut self, out: &mut String) {
        self.close(out);
        let r = envelope(&self.id, &self.model, self.created, "completed", std::mem::take(&mut self.items), Some(&self.usage), self.finish);
        let kind = if r["status"] == "incomplete" { "response.incomplete" } else { "response.completed" };
        self.emit(kind, json!({ "response": r }), out);
    }
}
