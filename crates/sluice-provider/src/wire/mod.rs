pub mod anthropic;
pub mod gemini;
pub mod ollama;
pub mod openai;
pub mod responses;

use serde_json::{Map, Value};
use sluice_core::{GatewayError, StreamEvent, sse::Frame};

/// Turns upstream frames into canonical events.
pub trait Decoder: Send {
    fn frame(&mut self, f: &Frame, out: &mut Vec<StreamEvent>) -> Result<(), String>;
    /// True once the provider signalled a proper end of stream.
    fn finished(&self) -> bool;
}

/// Turns canonical events into client wire bytes.
pub trait Encoder: Send {
    fn event(&mut self, ev: &StreamEvent, out: &mut String);
    /// Called once after `Finish` was encoded and the stream ended cleanly.
    fn end(&mut self, out: &mut String);
}

pub(crate) fn bad(m: impl Into<String>) -> GatewayError {
    GatewayError::invalid(m)
}
pub(crate) fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k)?.as_str().map(String::from)
}
pub(crate) fn n(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}
/// Removes a key, treating JSON null as absent.
pub(crate) fn take(m: &mut Map<String, Value>, k: &str) -> Option<Value> {
    m.remove(k).filter(|v| !v.is_null())
}
/// Tiers change the price, so only the default is accepted, and none is sent.
pub(crate) fn service_tier(m: &mut Map<String, Value>) -> Result<(), GatewayError> {
    match take(m, "service_tier") {
        Some(t) if !["auto", "default", "standard_only"].iter().any(|d| t == **d) => Err(GatewayError::new(
            sluice_core::ErrorKind::UnsupportedFeature,
            format!("service_tier {t} is not supported; budgets assume standard prices"),
        )),
        _ => Ok(()),
    }
}
pub(crate) fn parse_obj(text: &str) -> Value {
    if text.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(text).unwrap_or_else(|_| Value::Object(Map::new()))
    }
}
pub(crate) fn push_sse(out: &mut String, event: Option<&str>, data: &Value) {
    use std::fmt::Write;
    if let Some(e) = event {
        let _ = writeln!(out, "event: {e}");
    }
    let _ = write!(out, "data: {data}\n\n");
}
/// Splits `data:image/png;base64,AAAA` into media type and payload.
pub(crate) fn data_uri(u: &str) -> Option<(&str, &str)> {
    let (head, data) = u.strip_prefix("data:")?.split_once(',')?;
    Some((head.strip_suffix(";base64")?, data))
}

/// Tracks open tool calls that arrive keyed by an arbitrary upstream index.
#[derive(Default)]
pub(crate) struct ToolSlots {
    keys: Vec<(u64, bool)>,
}
impl ToolSlots {
    pub fn open(&mut self, key: u64) -> usize {
        self.keys.push((key, true));
        self.keys.len() - 1
    }
    pub fn find(&self, key: u64) -> Option<usize> {
        self.keys.iter().rposition(|k| k.0 == key)
    }
    pub fn close(&mut self, i: usize, out: &mut Vec<StreamEvent>) {
        if let Some(k) = self.keys.get_mut(i)
            && std::mem::take(&mut k.1)
        {
            out.push(StreamEvent::ToolEnd { index: i });
        }
    }
    pub fn close_all(&mut self, out: &mut Vec<StreamEvent>) {
        for i in 0..self.keys.len() {
            self.close(i, out);
        }
    }
    pub fn any(&self) -> bool {
        !self.keys.is_empty()
    }
}
