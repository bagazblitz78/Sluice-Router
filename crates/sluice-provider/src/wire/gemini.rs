//! Google Gemini generateContent.

use super::*;
use serde_json::json;
use sluice_core::*;
use std::collections::HashMap;

/// Documented placeholder for tool calls whose signature was lost in transit.
const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

pub fn build_request(r: &ChatRequest, max_output: u64) -> Value {
    let names: HashMap<&str, &str> =
        r.messages.iter().flat_map(|m| m.tool_calls.iter().map(|t| (t.id.as_str(), t.name.as_str()))).collect();
    let mut contents: Vec<(&str, Vec<Value>)> = vec![];
    for m in r.messages.iter().filter(|m| !m.is_instruction()) {
        let role = if m.role == Role::Assistant { "model" } else { "user" };
        let parts: Vec<Value> = if m.role == Role::Tool {
            let id = m.tool_call_id.as_deref().unwrap_or_default();
            let key = if m.is_error { "error" } else { "result" };
            vec![json!({"functionResponse":{"id":id,"name":names.get(id).copied().unwrap_or("tool"),"response":{key:m.joined_text()}}})]
        } else {
            let mut p: Vec<Value> = m
                .content
                .iter()
                .filter_map(|p| match p {
                    Part::Text { text } if !text.is_empty() => Some(json!({ "text": text })),
                    Part::Image { url, .. } => data_uri(url).map(|(mt, d)| json!({"inlineData":{"mimeType":mt,"data":d}})),
                    Part::Audio { data, format } => Some(json!({"inlineData":{"mimeType":format!("audio/{format}"),"data":data}})),
                    _ => None,
                })
                .collect();
            for (i, t) in m.tool_calls.iter().enumerate() {
                let mut c = json!({"functionCall":{"id":t.id,"name":t.name,"args":parse_obj(&t.arguments)}});
                match &t.signature {
                    Some(s) => c["thoughtSignature"] = json!(s),
                    // Only the first call of a step is validated.
                    None if i == 0 => c["thoughtSignature"] = json!(SKIP_SIGNATURE),
                    None => {}
                }
                p.push(c);
            }
            p
        };
        match contents.last_mut() {
            Some((r, p)) if *r == role => p.extend(parts),
            _ if parts.is_empty() => {}
            _ => contents.push((role, parts)),
        }
    }
    let mut g = json!({ "maxOutputTokens": max_output });
    for (k, v) in
        [("temperature", r.temperature.map(|v| json!(v))), ("topP", r.top_p.map(|v| json!(v))), ("seed", r.seed.map(|v| json!(v)))]
    {
        if let Some(v) = v {
            g[k] = v;
        }
    }
    if !r.stop.is_empty() {
        g["stopSequences"] = json!(r.stop);
    }
    match &r.response_format {
        ResponseFormat::Text => {}
        ResponseFormat::JsonObject => g["responseMimeType"] = json!("application/json"),
        ResponseFormat::JsonSchema { schema, .. } => {
            g["responseMimeType"] = json!("application/json");
            g["responseJsonSchema"] = schema.clone();
        }
    }
    if let Some(e) = &r.reasoning_effort {
        let level = match e.as_str() {
            "none" | "minimal" => "minimal",
            "low" => "low",
            "medium" => "medium",
            _ => "high",
        };
        g["thinkingConfig"] = json!({"thinkingLevel": level, "includeThoughts": true});
    }
    let mut o =
        json!({"contents": contents.into_iter().map(|(r, p)| json!({"role":r,"parts":p})).collect::<Vec<_>>(), "generationConfig": g});
    let system: Vec<Value> = r.messages.iter().filter(|m| m.is_instruction()).map(|m| json!({"text": m.joined_text()})).collect();
    if !system.is_empty() {
        o["systemInstruction"] = json!({ "parts": system });
    }
    if !r.tools.is_empty() {
        let f: Vec<Value> = r
            .tools
            .iter()
            .map(|t| json!({"name":t.name,"description":t.description.clone().unwrap_or_default(),"parametersJsonSchema":t.parameters}))
            .collect();
        o["tools"] = json!([{ "functionDeclarations": f }]);
        o["toolConfig"] = json!({"functionCallingConfig": match &r.tool_choice {
            Some(ToolChoice::None) => json!({"mode":"NONE"}),
            Some(ToolChoice::Required) => json!({"mode":"ANY"}),
            Some(ToolChoice::Named(n)) => json!({"mode":"ANY","allowedFunctionNames":[n]}),
            _ => json!({"mode":"AUTO"}),
        }});
    }
    o
}

fn parse_usage(u: &Value) -> Option<Usage> {
    u.get("promptTokenCount")?;
    let thoughts = n(u, "thoughtsTokenCount");
    Some(Usage {
        input: n(u, "promptTokenCount") + n(u, "toolUsePromptTokenCount"),
        output: n(u, "candidatesTokenCount") + thoughts,
        cached_input: n(u, "cachedContentTokenCount"),
        cache_write: 0,
        reasoning: thoughts,
    })
}

/// Shared by streaming and unary responses, which have the same shape.
#[derive(Default)]
pub struct GeminiDecoder {
    tools: ToolSlots,
    finish: bool,
}
impl GeminiDecoder {
    fn value(&mut self, v: &Value, out: &mut Vec<StreamEvent>) -> Result<(), String> {
        if let Some(e) = v.get("error") {
            return Err(e["message"].as_str().unwrap_or("provider error").into());
        }
        if let Some(b) = v["promptFeedback"]["blockReason"].as_str() {
            out.push(StreamEvent::Warning(format!("prompt blocked: {b}")));
            out.push(StreamEvent::Finish(FinishReason::ContentFilter));
            self.finish = true;
        }
        let c = &v["candidates"][0];
        for p in c["content"]["parts"].as_array().into_iter().flatten() {
            if let Some(f) = p.get("functionCall") {
                let index = self.tools.open(self.tools_len());
                out.push(StreamEvent::ToolStart {
                    index,
                    id: s(f, "id").unwrap_or_else(|| new_id("call")),
                    name: s(f, "name").ok_or("functionCall without name")?,
                    signature: s(p, "thoughtSignature"),
                });
                out.push(StreamEvent::ToolArgs { index, delta: f.get("args").map_or("{}".into(), |a| a.to_string()) });
                self.tools.close(index, out);
            } else if let Some(t) = p["text"].as_str().filter(|t| !t.is_empty()) {
                out.push(if p["thought"] == true { StreamEvent::ReasoningDelta(t.into()) } else { StreamEvent::TextDelta(t.into()) });
            }
        }
        if let Some(u) = parse_usage(&v["usageMetadata"]) {
            out.push(StreamEvent::Usage(u));
        }
        if let Some(r) = c["finishReason"].as_str().filter(|_| !self.finish) {
            self.finish = true;
            out.push(StreamEvent::Finish(match r {
                "MAX_TOKENS" => FinishReason::Length,
                "STOP" if self.tools.any() => FinishReason::ToolCalls,
                "STOP" => FinishReason::Stop,
                "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => return Err(format!("model produced an unusable tool call ({r})")),
                _ => FinishReason::ContentFilter,
            }));
        }
        Ok(())
    }
    fn tools_len(&self) -> u64 {
        self.tools.keys.len() as u64
    }
}
impl Decoder for GeminiDecoder {
    fn frame(&mut self, f: &Frame, out: &mut Vec<StreamEvent>) -> Result<(), String> {
        self.value(&serde_json::from_str(&f.data).map_err(|e| format!("invalid JSON chunk: {e}"))?, out)
    }
    fn finished(&self) -> bool {
        self.finish
    }
}

pub fn parse_response(v: &Value) -> Result<ChatResponse, String> {
    let mut d = GeminiDecoder::default();
    let mut ev = vec![];
    d.value(v, &mut ev)?;
    if !d.finish {
        return Err("response has no finishReason".into());
    }
    let mut a = Aggregator::default();
    ev.iter().for_each(|e| a.push(e));
    Ok(a.finish())
}
