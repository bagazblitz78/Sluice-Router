use proptest::prelude::*;
use serde_json::{Value, json};
use sluice_core::sse::{FrameDecoder, Framing};
use sluice_core::*;
use sluice_provider::wire::{Decoder, Encoder, anthropic, gemini, ollama, openai, responses};

fn decode(d: &mut dyn Decoder, framing: Framing, wire: &str) -> Result<ChatResponse, String> {
    let mut f = FrameDecoder::new(framing, 1 << 20);
    let (mut frames, mut ev) = (vec![], vec![]);
    f.feed(wire.as_bytes(), &mut frames).unwrap();
    f.finish(&mut frames).unwrap();
    for x in &frames {
        d.frame(x, &mut ev)?;
    }
    if !d.finished() {
        return Err("unfinished".into());
    }
    let mut a = Aggregator::default();
    ev.iter().for_each(|e| a.push(e));
    Ok(a.finish())
}
fn encode(e: &mut dyn Encoder, r: &ChatResponse) -> String {
    let mut out = String::new();
    for ev in response_events(r) {
        e.event(&ev, &mut out);
    }
    e.end(&mut out);
    out
}
fn call(id: &str, args: &str) -> ToolCall {
    ToolCall { id: id.into(), name: "f".into(), arguments: args.into(), signature: None }
}
fn sample() -> ChatResponse {
    ChatResponse {
        text: "héllo".into(),
        reasoning: String::new(),
        thinking: vec![],
        tool_calls: vec![call("a", r#"{"x":1}"#), call("b", r#"{"y":[2]}"#)],
        finish: FinishReason::ToolCalls,
        usage: Some(Usage { input: 10, output: 7, cached_input: 4, cache_write: 0, reasoning: 0 }),
    }
}

/// Encoding for a client and decoding as an upstream must agree.
#[test]
fn stream_round_trips() {
    let r = sample();
    let w = encode(&mut openai::ChatEncoder::new("i".into(), "m".into(), 1, true), &r);
    assert_eq!(decode(&mut openai::ChatDecoder::default(), Framing::Sse, &w).unwrap(), r);
    let w = encode(&mut anthropic::MessagesEncoder::new("i".into(), "m".into(), 9), &r);
    assert_eq!(decode(&mut anthropic::MessagesDecoder::default(), Framing::Sse, &w).unwrap(), r);
    let w = encode(&mut responses::ResponsesEncoder::new("i".into(), "m".into(), 1), &r);
    assert_eq!(decode(&mut responses::ResponsesDecoder::default(), Framing::Sse, &w).unwrap(), r);
}

#[test]
fn unary_round_trips() {
    let r = sample();
    assert_eq!(openai::parse_response(&openai::build_response(&r, "i", "m", 1)).unwrap(), r);
    assert_eq!(anthropic::parse_response(&anthropic::build_response(&r, "i", "m")).unwrap(), r);
    assert_eq!(responses::parse_response(&responses::build_response(&r, "i", "m", 1)).unwrap(), r);
}

#[test]
fn signed_thinking_survives_anthropic_round_trip() {
    let mut r = sample();
    r.thinking = vec![
        Part::Thinking { text: "one".into(), signature: Some("s1".into()) },
        Part::Thinking { text: "".into(), signature: Some("redacted:zz".into()) },
        Part::Thinking { text: "two".into(), signature: Some("s2".into()) },
    ];
    r.reasoning = "onetwo".into();
    assert_eq!(anthropic::parse_response(&anthropic::build_response(&r, "i", "m")).unwrap(), r);
    let w = encode(&mut anthropic::MessagesEncoder::new("i".into(), "m".into(), 9), &r);
    assert_eq!(decode(&mut anthropic::MessagesDecoder::default(), Framing::Sse, &w).unwrap(), r);
}

#[test]
fn openai_request_round_trip_preserves_everything() {
    let v = json!({"model":"m","max_tokens":5,"temperature":0.5,"stop":["x"],"seed":3,"top_k":7,"frequency_penalty":0.1,
        "messages":[{"role":"system","content":"s"},{"role":"user","content":[{"type":"text","text":"t"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AA"}}]},
            {"role":"assistant","content":null,"tool_calls":[{"id":"a","type":"function","function":{"name":"f","arguments":"{\"z\":1, \"a\":2}"}}]},
            {"role":"tool","tool_call_id":"a","content":"ok"}],
        "tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"z":{},"a":{}}}}}],
        "tool_choice":"required","response_format":{"type":"json_schema","json_schema":{"name":"n","schema":{"type":"object"},"strict":true}}});
    let r = openai::parse_request(v.clone()).unwrap();
    let out = openai::build_request(&r, "m", false, 5, Default::default());
    assert_eq!(out, v);
    let keys: Vec<_> = out["tools"][0]["function"]["parameters"]["properties"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["z", "a"], "schema property order matters to models");
}

#[test]
fn unsupported_features_are_rejected_not_dropped() {
    let base = |k: &str, v: Value| {
        let mut b = json!({"model":"m","messages":[{"role":"user","content":"x"}]});
        b[k] = v;
        openai::parse_request(b)
    };
    assert!(base("n", json!(2)).is_err() && base("n", json!(1)).is_ok());
    assert!(base("logprobs", json!(true)).is_err() && base("logprobs", json!(false)).is_ok());
    assert!(base("functions", json!([])).is_err());
    assert!(responses::parse_request(json!({"model":"m","input":"x","previous_response_id":"r"})).is_err());
    assert!(
        anthropic::parse_request(json!({"model":"m","max_tokens":1,"messages":[{"role":"user","content":[{"type":"document"}]}]})).is_err()
    );
    use sluice_config::ProviderKind::*;
    let r = base("top_k", json!(5)).unwrap();
    assert!(sluice_provider::adapter_for(Gemini).objection(&r).is_some());
    assert!(sluice_provider::adapter_for(Vllm).objection(&r).is_none());
}

/// Fields that make an upstream pick another model or charge more must not
/// slip past budgets and model policy.
#[test]
fn cost_and_model_changing_fields_are_refused() {
    use sluice_config::ProviderKind::*;
    let with = |k: &str, v: Value| {
        let mut b = json!({"model":"m","max_tokens":5,"messages":[{"role":"user","content":"x"}]});
        b[k] = v;
        b
    };
    for (k, v) in [
        ("models", json!(["paid/x"])),
        ("route", json!("fallback")),
        ("plugins", json!([{"id":"web"}])),
        ("provider", json!({"order":["x"]})),
        ("best_of", json!(8)),
        ("extra_body", json!({})),
        ("made_up", json!(1)),
    ] {
        let r = openai::parse_request(with(k, v)).unwrap();
        for kind in [OpenaiCompatible, Openrouter, Ninerouter, Openai, Vllm, LlamaCpp, OpenaiResponses, Anthropic, Gemini, Ollama] {
            assert!(sluice_provider::adapter_for(kind).objection(&r).is_some(), "{k} on {kind:?}");
        }
        assert!(sluice_provider::adapter_with(Vllm, &[k.into()]).objection(&r).is_none());
    }
    for tier in ["priority", "flex", "fast"] {
        assert!(openai::parse_request(with("service_tier", json!(tier))).is_err());
        assert!(anthropic::parse_request(with("service_tier", json!(tier))).is_err());
    }
    let r = openai::parse_request(with("service_tier", json!("auto"))).unwrap();
    assert!(r.extra.is_empty());
    // Hosted tools bill separately.
    let hosted = json!([{"type":"web_search"}]);
    assert!(openai::parse_request(with("tools", hosted.clone())).is_err());
    assert!(responses::parse_request(json!({"model":"m","input":"x","tools":hosted})).is_err());
    assert!(anthropic::parse_request(with("tools", json!([{"type":"web_search_20250305","name":"web_search"}]))).is_err());
}

#[test]
fn anthropic_request_conversion() {
    let v = json!({"model":"m","max_tokens":9,"system":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}],
        "messages":[{"role":"user","content":"q"},
            {"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":"s"},{"type":"tool_use","id":"a","name":"f","input":{"b":1}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"bad","is_error":true},{"type":"text","text":"go on"}]}],
        "tools":[{"name":"f","input_schema":{"type":"object"}}]});
    let r = anthropic::parse_request(v).unwrap();
    assert_eq!(r.messages.iter().map(|m| m.role).collect::<Vec<_>>(), [Role::System, Role::User, Role::Assistant, Role::Tool, Role::User]);
    let out = anthropic::build_request(&r, "m", false, 9);
    assert_eq!(out["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(out["messages"][1]["content"][0], json!({"type":"thinking","thinking":"t","signature":"s"}));
    let last = &out["messages"][2];
    assert_eq!(
        (last["role"].as_str(), last["content"].as_array().unwrap().len()),
        (Some("user"), 2),
        "tool results and text share one user turn"
    );
    assert_eq!(last["content"][0]["is_error"], true);
    let oa = openai::build_request(&r, "m", false, 9, Default::default());
    assert_eq!(oa["messages"][2]["tool_calls"][0]["function"]["arguments"], r#"{"b":1}"#);
}

#[test]
fn decodes_provider_streams() {
    let g = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hm\",\"thought\":true},{\"text\":\"Hi\"}]}}]}\n\ndata: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"f\",\"args\":{\"a\":1}},\"thoughtSignature\":\"sig\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2,\"thoughtsTokenCount\":5}}\n\n";
    let r = decode(&mut gemini::GeminiDecoder::default(), Framing::Sse, g).unwrap();
    assert_eq!((r.text.as_str(), r.reasoning.as_str(), r.finish), ("Hi", "hm", FinishReason::ToolCalls));
    assert_eq!(r.tool_calls[0].signature.as_deref(), Some("sig"));
    assert_eq!(r.usage.unwrap(), Usage { input: 3, output: 7, reasoning: 5, ..Default::default() });
    let o = "{\"message\":{\"content\":\"He\"},\"done\":false}\n{\"message\":{\"content\":\"y\"},\"done\":false}\n{\"message\":{\"content\":\"\"},\"done\":true,\"done_reason\":\"length\",\"prompt_eval_count\":4,\"eval_count\":2}\n";
    let r = decode(&mut ollama::OllamaDecoder::default(), Framing::Ndjson, o).unwrap();
    assert_eq!((r.text.as_str(), r.finish, r.usage.unwrap().total()), ("Hey", FinishReason::Length, 6));
}

#[test]
fn stream_defects() {
    let d = |w: &str| decode(&mut openai::ChatDecoder::default(), Framing::Sse, w);
    let c = |delta: Value, f: Value| format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":delta,"finish_reason":f}]}));
    let body = c(json!({"content":"a"}), Value::Null);
    assert!(d(&body).is_err(), "truncated");
    assert!(d(&format!("{body}data: [DONE]\n\n")).is_err(), "no finish reason");
    assert!(d(&format!("{body}data: {{\"cho\n\n")).is_err(), "broken JSON");
    assert!(d(&format!("{body}data: {{\"error\":{{\"message\":\"boom\"}}}}\n\n")).is_err());
    assert!(d(&c(json!({"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}), Value::Null)).is_err(), "arguments before name");
    let dup = format!("{body}{0}{0}data: [DONE]\n\ndata: [DONE]\n\n", c(json!({}), json!("stop")));
    assert_eq!(d(&dup).unwrap().text, "a");
    assert_eq!(d(&format!("{body}{}", c(json!({}), json!("stop")))).unwrap().usage, None, "missing usage stays unknown");
}

#[test]
fn hidden_reasoning_is_billed_as_output() {
    let u = openai::parse_usage(&json!({"prompt_tokens":10,"completion_tokens":5,"total_tokens":40})).unwrap();
    assert_eq!(u.output, 30);
}

#[test]
fn router_prices_are_exact() {
    let a = sluice_provider::adapter_for(sluice_config::ProviderKind::Openrouter);
    let l = a.parse_models(
        &json!({"data":[{"id":"x","context_length":9,"pricing":{"prompt":"0.00000015","completion":"0.0000006","request":"0"}}]}),
    );
    let p = l[0].pricing.unwrap();
    assert_eq!((p.input.to_string(), p.output.to_string()), ("0.15".into(), "0.60".into()));
}

proptest! {
    /// Arbitrary bytes from a provider must never panic a decoder.
    #[test]
    fn decoders_never_panic(lines in proptest::collection::vec("\\PC{0,80}", 0..8), j in proptest::collection::vec(any_event(), 0..8)) {
        let wire: String = lines.iter().map(|l| format!("data: {l}\n\n")).chain(j.iter().map(|v| format!("data: {v}\n\n"))).collect();
        let _ = decode(&mut openai::ChatDecoder::default(), Framing::Sse, &wire);
        let _ = decode(&mut anthropic::MessagesDecoder::default(), Framing::Sse, &wire);
        let _ = decode(&mut responses::ResponsesDecoder::default(), Framing::Sse, &wire);
        let _ = decode(&mut gemini::GeminiDecoder::default(), Framing::Sse, &wire);
        for v in &j {
            let _ = (openai::parse_request(v.clone()), anthropic::parse_request(v.clone()), responses::parse_request(v.clone()));
            let _ = (openai::parse_response(v), anthropic::parse_response(v), responses::parse_response(v), gemini::parse_response(v), ollama::parse_response(v));
        }
    }
}
fn any_event() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        "[a-z_]{0,8}".prop_map(Value::from)
    ];
    let keys = prop::sample::select(vec![
        "type",
        "choices",
        "delta",
        "tool_calls",
        "function",
        "index",
        "content",
        "message",
        "usage",
        "candidates",
        "parts",
        "functionCall",
        "messages",
        "role",
        "input",
        "item",
        "response",
        "output",
        "tools",
        "name",
        "error",
    ]);
    leaf.prop_recursive(5, 40, 5, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            prop::collection::vec((keys.clone(), inner), 0..6)
                .prop_map(|kv| Value::Object(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())),
        ]
    })
}
