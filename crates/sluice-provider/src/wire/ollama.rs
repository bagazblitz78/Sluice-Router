//! Ollama native `/api/chat`.

use super::*;
use serde_json::json;
use sluice_core::*;
use std::collections::HashMap;

pub fn build_request(r: &ChatRequest, model: &str, stream: bool, max_output: u64, num_ctx: Option<u64>) -> Value {
    let names: HashMap<&str, &str> =
        r.messages.iter().flat_map(|m| m.tool_calls.iter().map(|t| (t.id.as_str(), t.name.as_str()))).collect();
    let messages: Vec<Value> = r
        .messages
        .iter()
        .map(|m| {
            let role = if m.role == Role::Developer { Role::System } else { m.role };
            let mut o = json!({"role": role, "content": m.joined_text()});
            let images: Vec<&str> =
                m.content.iter().filter_map(|p| if let Part::Image { url, .. } = p { data_uri(url).map(|d| d.1) } else { None }).collect();
            if !images.is_empty() {
                o["images"] = json!(images);
            }
            if !m.tool_calls.is_empty() {
                o["tool_calls"] =
                    m.tool_calls.iter().map(|t| json!({"function":{"name":t.name,"arguments":parse_obj(&t.arguments)}})).collect();
            }
            if let Some(n) = m.tool_call_id.as_deref().and_then(|i| names.get(i)) {
                o["tool_name"] = json!(n);
            }
            o
        })
        .collect();
    let mut opts = json!({ "num_predict": max_output });
    // Without num_ctx Ollama silently truncates to its default window.
    let set = [
        ("num_ctx", num_ctx.map(|v| json!(v))),
        ("temperature", r.temperature.map(|v| json!(v))),
        ("top_p", r.top_p.map(|v| json!(v))),
        ("seed", r.seed.map(|v| json!(v))),
        ("stop", (!r.stop.is_empty()).then(|| json!(r.stop))),
        ("top_k", r.extra.get("top_k").cloned()),
    ];
    for (k, v) in set {
        if let Some(v) = v {
            opts[k] = v;
        }
    }
    let mut o = json!({"model":model,"messages":messages,"stream":stream,"options":opts});
    if !r.tools.is_empty() {
        o["tools"] = r
            .tools
            .iter()
            .map(|t| json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}}))
            .collect();
    }
    match &r.response_format {
        ResponseFormat::Text => {}
        ResponseFormat::JsonObject => o["format"] = json!("json"),
        ResponseFormat::JsonSchema { schema, .. } => o["format"] = schema.clone(),
    }
    if let Some(e) = &r.reasoning_effort {
        o["think"] = json!(e != "none");
    }
    o
}

#[derive(Default)]
pub struct OllamaDecoder {
    tools: ToolSlots,
    done: bool,
}
impl OllamaDecoder {
    fn value(&mut self, v: &Value, out: &mut Vec<StreamEvent>) -> Result<(), String> {
        if let Some(e) = v["error"].as_str() {
            return Err(e.into());
        }
        let m = &v["message"];
        if let Some(t) = m["thinking"].as_str().filter(|t| !t.is_empty()) {
            out.push(StreamEvent::ReasoningDelta(t.into()));
        }
        if let Some(t) = m["content"].as_str().filter(|t| !t.is_empty()) {
            out.push(StreamEvent::TextDelta(t.into()));
        }
        for t in m["tool_calls"].as_array().into_iter().flatten() {
            let index = self.tools.open(self.tools.keys.len() as u64);
            let f = &t["function"];
            out.push(StreamEvent::ToolStart {
                index,
                id: s(t, "id").unwrap_or_else(|| new_id("call")),
                name: s(f, "name").ok_or("tool call without name")?,
                signature: None,
            });
            out.push(StreamEvent::ToolArgs { index, delta: f.get("arguments").map_or("{}".into(), |a| a.to_string()) });
            self.tools.close(index, out);
        }
        if v["done"] == true && !self.done {
            self.done = true;
            if v.get("eval_count").is_some() {
                out.push(StreamEvent::Usage(Usage { input: n(v, "prompt_eval_count"), output: n(v, "eval_count"), ..Default::default() }));
            }
            out.push(StreamEvent::Finish(match v["done_reason"].as_str() {
                Some("length") => FinishReason::Length,
                _ if self.tools.any() => FinishReason::ToolCalls,
                _ => FinishReason::Stop,
            }));
        }
        Ok(())
    }
}
impl Decoder for OllamaDecoder {
    fn frame(&mut self, f: &Frame, out: &mut Vec<StreamEvent>) -> Result<(), String> {
        self.value(&serde_json::from_str(&f.data).map_err(|e| format!("invalid JSON line: {e}"))?, out)
    }
    fn finished(&self) -> bool {
        self.done
    }
}

pub fn parse_response(v: &Value) -> Result<ChatResponse, String> {
    let mut d = OllamaDecoder::default();
    let mut ev = vec![];
    d.value(v, &mut ev)?;
    if !d.done {
        return Err("incomplete response".into());
    }
    let mut a = Aggregator::default();
    ev.iter().for_each(|e| a.push(e));
    Ok(a.finish())
}
