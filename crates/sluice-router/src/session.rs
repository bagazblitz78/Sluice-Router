//! Bounded per-session memory: model affinity, escalation, progress tracking.
//! Session text is never stored, only hashes and counters.

use lru::LruCache;
use serde::Serialize;
use sluice_config::Agent;
use sluice_core::{ChatRequest, Role, json::sha256_hex};
use std::num::NonZeroUsize;
use std::sync::Mutex;

#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionView {
    pub model: Option<String>,
    pub alias: Option<String>,
    pub last_at: i64,
    pub requests: u32,
    /// Consecutive failed upstream or invalid-output results.
    pub failures: u32,
    pub escalation: u8,
    pub escalated_at: i64,
    pub tool_calls: u32,
    /// Length of the current run of identical tool calls.
    pub repeated_calls: u32,
    pub phase: &'static str,
}

pub struct SessionTracker {
    map: Mutex<LruCache<String, SessionView>>,
}

/// What the conversation itself shows about progress.
fn repeated_calls(req: &ChatRequest) -> u32 {
    let mut calls = req.messages.iter().rev().flat_map(|m| m.tool_calls.iter().rev()).map(|t| (&t.name, &t.arguments));
    let Some(last) = calls.next() else { return 0 };
    1 + calls.take_while(|c| *c == last).count() as u32
}

/// Infers the coding-agent phase from tool activity.
fn phase(req: &ChatRequest) -> &'static str {
    if req.tools.is_empty() {
        return "conversation";
    }
    let recent: Vec<String> = req
        .messages
        .iter()
        .rev()
        .flat_map(|m| m.tool_calls.iter().rev())
        .take(4)
        .map(|t| format!("{} {}", t.name, t.arguments).to_lowercase())
        .collect();
    let any = |ks: &[&str]| recent.iter().any(|r| ks.iter().any(|k| r.contains(k)));
    let failed = req
        .messages
        .iter()
        .rev()
        .take_while(|m| m.role == Role::Tool)
        .any(|m| m.is_error || m.texts().any(|t| t.contains("FAILED") || t.contains("error[")));
    if recent.is_empty() {
        "understanding"
    } else if failed {
        "failure_analysis"
    } else if any(&["test", "cargo check", "npm run", "pytest"]) {
        "testing"
    } else if any(&["edit", "write", "patch"]) {
        "implementation"
    } else {
        "exploration"
    }
}

impl SessionTracker {
    pub fn new(cap: usize) -> Self {
        Self { map: Mutex::new(LruCache::new(NonZeroUsize::new(cap).unwrap_or(NonZeroUsize::MIN))) }
    }

    fn with<T>(&self, f: impl FnOnce(&mut LruCache<String, SessionView>) -> T) -> T {
        f(&mut self.map.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Updates progress from the incoming conversation and returns a copy.
    pub fn observe(&self, key: &str, req: &ChatRequest, cfg: &Agent, now: i64) -> SessionView {
        let repeated = repeated_calls(req);
        let failed_tools = req.messages.iter().rev().filter(|m| m.role == Role::Tool).take(cfg.escalate_after_failures.max(1) as usize);
        let failing = {
            let v: Vec<bool> = failed_tools.map(|m| m.is_error).collect();
            v.len() >= cfg.escalate_after_failures.max(1) as usize && v.iter().all(|x| *x)
        };
        self.with(|m| {
            let s = m.get_or_insert_mut(key.to_string(), SessionView::default);
            s.last_at = now;
            s.requests += 1;
            s.tool_calls = req.messages.iter().map(|m| m.tool_calls.len() as u32).sum();
            s.repeated_calls = repeated;
            s.phase = phase(req);
            let trigger = cfg.escalate_after_failures > 0
                && (s.failures >= cfg.escalate_after_failures || failing || repeated > cfg.escalate_after_failures);
            let cooled = s.escalated_at == 0 || now - s.escalated_at >= cfg.escalation_cooldown_seconds as i64 * 1000;
            if trigger && cooled && s.escalation < 2 {
                s.escalation += 1;
                s.escalated_at = now;
                s.failures = 0;
                // A stuck model should not keep its affinity.
                s.model = None;
            } else if !trigger && s.escalation > 0 && cooled {
                s.escalation -= 1;
                s.escalated_at = now;
            }
            s.clone()
        })
    }

    pub fn finish(&self, key: &str, alias: &str, model: Option<&str>, ok: bool) {
        self.with(|m| {
            if let Some(s) = m.get_mut(key) {
                if ok {
                    s.failures = 0;
                    s.model = model.map(String::from);
                    s.alias = Some(alias.to_string());
                } else {
                    s.failures += 1;
                }
            }
        })
    }

    pub fn len(&self) -> usize {
        self.with(|m| m.len())
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Stable conversation identity when the client sends no session header.
pub fn conversation_id(req: &ChatRequest) -> String {
    let mut s = String::new();
    for m in req.messages.iter().filter(|m| m.is_instruction()).take(1).chain(req.messages.iter().filter(|m| m.role == Role::User).take(1))
    {
        s.push_str(&m.joined_text());
        s.push('\0');
    }
    sha256_hex(s.as_bytes())[..32].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sluice_core::{Message, ToolCall};

    fn looped(n: usize) -> ChatRequest {
        let mut r = ChatRequest { messages: vec![Message::text(Role::User, "go")], ..Default::default() };
        for i in 0..n {
            let mut a = Message::text(Role::Assistant, "");
            a.tool_calls.push(ToolCall { id: i.to_string(), name: "read".into(), arguments: "{}".into(), signature: None });
            r.messages.push(a);
            r.messages.push(Message::tool_result(i.to_string(), "same", false));
        }
        r
    }

    #[test]
    fn escalates_once_per_cooldown() {
        let t = SessionTracker::new(10);
        let cfg = Agent::default();
        assert_eq!(t.observe("s", &looped(1), &cfg, 1).escalation, 0);
        let v = t.observe("s", &looped(3), &cfg, 2);
        assert_eq!((v.escalation, v.repeated_calls), (1, 3));
        assert_eq!(t.observe("s", &looped(4), &cfg, 3).escalation, 1);
        assert_eq!(t.observe("s", &looped(5), &cfg, 200_000).escalation, 2);
        assert_eq!(t.observe("s", &looped(1), &cfg, 400_000).escalation, 1);
    }

    #[test]
    fn bounded() {
        let t = SessionTracker::new(2);
        for i in 0..5 {
            t.observe(&i.to_string(), &looped(0), &Agent::default(), 0);
        }
        assert_eq!(t.len(), 2);
    }
}
