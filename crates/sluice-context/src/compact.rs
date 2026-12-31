//! Deterministic context compaction.
//!
//! Never altered: system/developer messages, the first and latest user
//! messages, the most recent messages, and the pairing of tool calls with
//! their results. Untrusted text is only ever shortened in place, so it cannot
//! move into a more trusted role.

use serde::{Deserialize, Serialize};
use sluice_config::Context as Cfg;
use sluice_core::{ChatRequest, Message, Part, Role, json::sha256_hex, tokens};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Report {
    pub stage: String,
    pub original_tokens: u64,
    pub compacted_tokens: u64,
    pub tokens_saved: u64,
    pub duplicates_removed: usize,
    pub messages_shortened: usize,
    pub messages_dropped: usize,
    pub preserved: Vec<String>,
    /// Cost of an external summary in nano-units, when one was generated.
    pub summary_cost_nanos: i64,
    pub duration_us: u64,
}

/// Lines worth keeping when tool output is cut down.
fn important(l: &str) -> bool {
    let l = l.to_ascii_lowercase();
    ["error", "fail", "panic", "exception", "warning", "denied", "refused", "fatal", "traceback"].iter().any(|k| l.contains(k))
}

/// Collapses runs of identical lines.
fn collapse_repeats(s: &str) -> Option<String> {
    let mut out: Vec<String> = vec![];
    let mut lines = s.lines().peekable();
    let mut saved = false;
    while let Some(l) = lines.next() {
        let mut n = 1;
        while lines.peek() == Some(&l) {
            lines.next();
            n += 1;
        }
        out.push(l.to_string());
        if n > 2 {
            out.push(format!("[previous line repeated {} more times]", n - 1));
            saved = true;
        } else if n == 2 {
            out.push(l.to_string());
        }
    }
    saved.then(|| out.join("\n"))
}

/// Keeps the head, the tail, and any lines that look like errors.
fn shorten(s: &str, keep: usize) -> Option<String> {
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= keep * 2 + 4 {
        // Few but very long lines (minified files, base64).
        if s.len() > 4000 {
            let cut = |n: usize| (0..=n.min(s.len())).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
            let tail = (s.len() - 800..s.len()).find(|i| s.is_char_boundary(*i)).unwrap_or(s.len());
            return Some(format!("{}\n[... {} bytes omitted ...]\n{}", &s[..cut(1600)], tail - cut(1600), &s[tail..]));
        }
        return None;
    }
    let (head, rest) = lines.split_at(keep);
    let (mid, tail) = rest.split_at(rest.len() - keep);
    let errs: Vec<&str> = mid.iter().copied().filter(|l| important(l)).take(20).collect();
    let mut out: Vec<String> = head.iter().map(|s| s.to_string()).collect();
    out.push(format!("[... {} lines omitted ...]", mid.len() - errs.len()));
    out.extend(errs.iter().map(|s| s.to_string()));
    out.extend(tail.iter().map(|s| s.to_string()));
    Some(out.join("\n"))
}

fn set_text(m: &mut Message, t: String) {
    m.content.retain(|p| !matches!(p, Part::Text { .. }));
    m.content.insert(0, Part::Text { text: t });
}

/// Indices that no stage may drop or shorten.
fn protected(req: &ChatRequest, cfg: &Cfg) -> HashSet<usize> {
    let n = req.messages.len();
    let mut p: HashSet<usize> = (n.saturating_sub(cfg.keep_recent_messages)..n).collect();
    p.extend(req.messages.iter().enumerate().filter(|(_, m)| m.is_instruction()).map(|(i, _)| i));
    let users = || req.messages.iter().enumerate().filter(|(_, m)| m.role == Role::User).map(|(i, _)| i);
    p.extend(users().next());
    p.extend(users().next_back());
    p
}

/// Compacts `req` for a window of `window` tokens. `Err` carries the report
/// when even the last stage cannot make it fit.
pub fn compact(req: &mut ChatRequest, window: u64, cfg: &Cfg) -> Result<Report, Report> {
    let started = std::time::Instant::now();
    let original = tokens::estimate_request(req);
    let mut r = Report {
        stage: "none".into(),
        original_tokens: original,
        compacted_tokens: original,
        preserved: ["instructions", "first and latest user messages", "recent messages", "tool call/result pairs", "error lines"]
            .map(String::from)
            .to_vec(),
        ..Default::default()
    };
    let usage = |t: u64| t as f64 / window.max(1) as f64;
    let done = |mut r: Report, req: &ChatRequest| {
        r.compacted_tokens = tokens::estimate_request(req);
        r.tokens_saved = r.original_tokens.saturating_sub(r.compacted_tokens);
        r.duration_us = started.elapsed().as_micros() as u64;
        r
    };
    if !cfg.enabled || usage(original) < cfg.dedupe_threshold {
        return if usage(original) > 1.0 { Err(done(r, req)) } else { Ok(done(r, req)) };
    }
    let keep = protected(req, cfg);

    if cfg.deduplicate {
        r.stage = "deduplicate".into();
        // Keep the newest copy of identical tool output or pasted user text.
        let mut seen: HashMap<String, ()> = HashMap::new();
        for i in (0..req.messages.len()).rev() {
            let m = &req.messages[i];
            if !matches!(m.role, Role::Tool | Role::User) {
                continue;
            }
            let t = m.joined_text();
            if t.len() < 200 {
                continue;
            }
            let key = sha256_hex(t.as_bytes());
            if seen.insert(key, ()).is_some() && !keep.contains(&i) {
                set_text(&mut req.messages[i], "[identical content appears later in this conversation]".into());
                r.duplicates_removed += 1;
            } else if m.role == Role::Tool
                && !keep.contains(&i)
                && let Some(s) = collapse_repeats(&t)
            {
                set_text(&mut req.messages[i], s);
                r.messages_shortened += 1;
            }
        }
    }
    let shorten_all = |req: &mut ChatRequest, r: &mut Report, lines: usize| {
        for i in 0..req.messages.len() {
            if keep.contains(&i) || req.messages[i].role != Role::Tool {
                continue;
            }
            if let Some(s) = shorten(&req.messages[i].joined_text(), lines) {
                set_text(&mut req.messages[i], s);
                r.messages_shortened += 1;
            }
        }
    };
    if usage(tokens::estimate_request(req)) >= cfg.compact_threshold {
        r.stage = "compact".into();
        shorten_all(req, &mut r, 20);
    }
    if usage(tokens::estimate_request(req)) >= cfg.summarize_threshold {
        r.stage = "summarize".into();
        shorten_all(req, &mut r, 5);
        for i in 0..req.messages.len() {
            let m = &req.messages[i];
            if !keep.contains(&i)
                && m.role == Role::Assistant
                && let Some(s) = shorten(&m.joined_text(), 6)
            {
                set_text(&mut req.messages[i], s);
                r.messages_shortened += 1;
            }
        }
    }
    if usage(tokens::estimate_request(req)) >= cfg.emergency_threshold {
        r.stage = "emergency".into();
        r.messages_dropped = drop_old_turns(req, &keep, (window as f64 * cfg.summarize_threshold) as u64);
    }
    let r = done(r, req);
    if usage(r.compacted_tokens) > 1.0 { Err(r) } else { Ok(r) }
}

/// Drops the oldest complete assistant/tool exchanges until under `target`,
/// leaving a note about what was removed. User messages always survive.
fn drop_old_turns(req: &mut ChatRequest, keep: &HashSet<usize>, target: u64) -> usize {
    let mut total = tokens::estimate_request(req);
    let mut remove = HashSet::new();
    let mut i = 0;
    while i < req.messages.len() && total > target {
        if req.messages[i].role != Role::Assistant {
            i += 1;
            continue;
        }
        let end = (i + 1..req.messages.len()).find(|j| req.messages[*j].role != Role::Tool).unwrap_or(req.messages.len());
        // An exchange is atomic: a call never outlives its result or vice versa.
        if (i..end).all(|j| !keep.contains(&j)) {
            total -= (i..end).map(|j| tokens::estimate_message(&req.messages[j])).sum::<u64>();
            remove.extend(i..end);
        }
        i = end;
    }
    if remove.is_empty() {
        return 0;
    }
    let first = remove.iter().min().copied().unwrap_or(0);
    let mut tools: Vec<String> = remove.iter().flat_map(|i| req.messages[*i].tool_calls.iter().map(|t| t.name.clone())).collect();
    tools.sort();
    tools.dedup();
    let note = format!(
        "[{} earlier assistant and tool messages were removed to fit the context window{}]",
        remove.len(),
        if tools.is_empty() { String::new() } else { format!("; tools used: {}", tools.join(", ")) }
    );
    let mut out = Vec::with_capacity(req.messages.len());
    for (i, m) in std::mem::take(&mut req.messages).into_iter().enumerate() {
        if i == first {
            out.push(Message::text(Role::Assistant, note.clone()));
        }
        if !remove.contains(&i) {
            out.push(m);
        }
    }
    req.messages = out;
    remove.len()
}

/// Old exchanges that an external summary could replace, as `(range, text)`.
pub fn summary_candidates(req: &ChatRequest, cfg: &Cfg) -> Option<(std::ops::Range<usize>, String)> {
    let keep = protected(req, cfg);
    let start = (0..req.messages.len()).find(|i| !keep.contains(i) && req.messages[*i].role == Role::Assistant)?;
    let mut end = start;
    while end < req.messages.len() && !keep.contains(&end) {
        end += 1;
    }
    // Do not separate a call from results that fall in the protected tail.
    while end > start && req.messages.get(end).is_some_and(|m| m.role == Role::Tool) {
        end -= 1;
    }
    if end < start + 4 || req.messages[start..end].iter().any(|m| m.role == Role::User) {
        return None;
    }
    let text = req.messages[start..end]
        .iter()
        .map(|m| {
            let calls: String = m.tool_calls.iter().map(|t| format!("\ncall {}({})", t.name, t.arguments)).collect();
            format!("<{:?}>\n{}{calls}", m.role, m.joined_text())
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some((start..end, text))
}

/// Replaces a range with a summary in the assistant role, never as an
/// instruction, because it derives from untrusted content.
pub fn with_summary(req: &mut ChatRequest, range: std::ops::Range<usize>, summary: &str) {
    let m = Message::text(Role::Assistant, format!("[Summary of earlier work, generated automatically]\n{summary}"));
    req.messages.splice(range, [m]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use sluice_core::ToolCall;

    fn convo(turns: usize, output: impl Fn(usize) -> String) -> ChatRequest {
        let mut m = vec![Message::text(Role::System, "Never touch /etc."), Message::text(Role::User, "Fix src/main.rs")];
        for i in 0..turns {
            let mut a = Message::text(Role::Assistant, format!("step {i}"));
            a.tool_calls.push(ToolCall { id: format!("c{i}"), name: "read".into(), arguments: "{}".into(), signature: None });
            m.push(a);
            m.push(Message::tool_result(format!("c{i}"), output(i), false));
        }
        m.push(Message::text(Role::User, "Continue, keep tests green"));
        ChatRequest { messages: m, ..Default::default() }
    }

    fn assert_sound(before: &ChatRequest, after: &ChatRequest) {
        let ins = |r: &ChatRequest| r.messages.iter().filter(|m| m.is_instruction()).cloned().collect::<Vec<_>>();
        assert_eq!(ins(before), ins(after), "instructions are untouched and nothing is promoted to one");
        let users = |r: &ChatRequest| r.messages.iter().filter(|m| m.role == Role::User).count();
        assert_eq!(users(before), users(after));
        assert_eq!(before.messages.last(), after.messages.last());
        let calls: Vec<_> = after.messages.iter().flat_map(|m| m.tool_calls.iter().map(|t| t.id.clone())).collect();
        let results: Vec<_> = after.messages.iter().filter_map(|m| m.tool_call_id.clone()).collect();
        assert_eq!(calls, results, "every call keeps its result");
    }

    #[test]
    fn untouched_below_threshold() {
        let mut r = convo(5, |i| format!("out {i}"));
        let b = r.clone();
        let rep = compact(&mut r, 1_000_000, &Cfg::default()).unwrap();
        assert_eq!((r, rep.stage.as_str()), (b, "none"));
    }

    #[test]
    fn duplicates_keep_the_newest_copy() {
        let big = "line of file content\n".repeat(200);
        let mut r = convo(12, |_| big.clone());
        let b = r.clone();
        let w = tokens::estimate_request(&r) * 10 / 7;
        let rep = compact(&mut r, w, &Cfg::default()).unwrap();
        assert!(rep.duplicates_removed >= 7 && rep.tokens_saved > 0);
        assert_sound(&b, &r);
    }

    #[test]
    fn errors_survive_shortening() {
        let out = |i: usize| {
            (0..300)
                .map(|l| if l == 150 { format!("error[E{i}]: mismatched") } else { format!("line {i} {l}") })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut r = convo(12, out);
        let b = r.clone();
        let w = (tokens::estimate_request(&r) as f64 / 0.9) as u64;
        let rep = compact(&mut r, w, &Cfg::default()).unwrap();
        assert!(rep.messages_shortened > 0);
        assert!(r.messages[3].joined_text().contains("error[E0]"));
        assert_sound(&b, &r);
    }

    #[test]
    fn impossible_requests_are_rejected_not_truncated() {
        let mut r = ChatRequest { messages: vec![Message::text(Role::User, "essential ".repeat(5000))], ..Default::default() };
        let b = r.clone();
        assert!(compact(&mut r, 100, &Cfg::default()).is_err());
        assert_eq!(r, b);
    }

    #[test]
    fn summary_range_never_splits_pairs() {
        let mut r = convo(12, |i| format!("out {i}"));
        let b = r.clone();
        let (range, _) = summary_candidates(&r, &Cfg::default()).unwrap();
        with_summary(&mut r, range, "did things");
        assert_sound(&b, &r);
    }

    proptest! {
        #[test]
        fn invariants_hold_at_any_pressure(turns in 0usize..30, lines in 1usize..200, pct in 30u64..400) {
            let mut r = convo(turns, |i| format!("row {}\n", i % 3).repeat(lines));
            let b = r.clone();
            let w = tokens::estimate_request(&r) * 100 / pct;
            let _ = compact(&mut r, w.max(1), &Cfg::default());
            assert_sound(&b, &r);
        }
    }
}
