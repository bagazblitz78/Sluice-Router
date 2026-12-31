//! Token estimation without provider tokenizers.
//!
//! `estimate` is a fast heuristic for routing and reporting. `upper_bound` is
//! the byte length: byte-level BPE and byte-fallback tokenizers never emit more
//! tokens than input bytes, so it is safe for strict budget reservations.

use crate::{ChatRequest, Message, Part};

/// Per-message framing overhead assumed by both estimators.
const MESSAGE_OVERHEAD: u64 = 8;

pub fn estimate(text: &str) -> u64 {
    let b = text.as_bytes();
    let (mut i, mut n) = (0, 0u64);
    while i < b.len() {
        let c = b[i];
        let start = i;
        let run = |i: &mut usize, f: fn(u8) -> bool| {
            while *i < b.len() && f(b[*i]) {
                *i += 1;
            }
        };
        if c.is_ascii_alphabetic() {
            run(&mut i, |c| c.is_ascii_alphabetic());
            n += ((i - start) as u64).div_ceil(6);
        } else if c.is_ascii_digit() {
            run(&mut i, |c| c.is_ascii_digit());
            n += ((i - start) as u64).div_ceil(3);
        } else if c == b' ' || c == b'\t' {
            run(&mut i, |c| c == b' ' || c == b'\t');
            // A single space merges into the next token.
            n += if i - start > 1 { ((i - start) as u64).div_ceil(8) } else { 0 };
        } else if c == b'\n' || c == b'\r' {
            run(&mut i, |c| c == b'\n' || c == b'\r');
            n += 1;
        } else if c >= 0x80 {
            run(&mut i, |c| c >= 0x80);
            // CJK is about 3 bytes and 1+ tokens per character.
            n += ((i - start) as u64).div_ceil(2);
        } else {
            while i < b.len() && b[i] == c {
                i += 1;
            }
            n += ((i - start) as u64).div_ceil(4);
        }
    }
    n
}

fn sum(req: &ChatRequest, image: u64, f: impl Fn(&str) -> u64 + Copy) -> u64 {
    let msgs: u64 = req.messages.iter().map(|m| message(m, image, f)).sum();
    let tools: u64 = req
        .tools
        .iter()
        .map(|t| f(&t.name) + t.description.as_deref().map_or(0, f) + f(&t.parameters.to_string()) + MESSAGE_OVERHEAD)
        .sum();
    let schema = match &req.response_format {
        crate::ResponseFormat::JsonSchema { schema, .. } => f(&schema.to_string()) + MESSAGE_OVERHEAD,
        _ => 0,
    };
    msgs + tools + schema + MESSAGE_OVERHEAD
}

fn message(m: &Message, image: u64, f: impl Fn(&str) -> u64) -> u64 {
    let parts: u64 = m
        .content
        .iter()
        .map(|p| match p {
            Part::Text { text } => f(text),
            Part::Thinking { text, signature } => f(text) + signature.as_deref().map_or(0, &f),
            Part::Image { .. } => image,
            // Roughly 25 tokens per second at 16 kB/s of base64 audio, rounded well up.
            Part::Audio { data, .. } => data.len() as u64 / 200 + 100,
        })
        .sum();
    let calls: u64 = m.tool_calls.iter().map(|c| f(&c.name) + f(&c.arguments) + f(&c.id) + MESSAGE_OVERHEAD).sum();
    parts + calls + m.name.as_deref().map_or(0, &f) + MESSAGE_OVERHEAD
}

pub fn estimate_message(m: &Message) -> u64 {
    message(m, 1100, estimate)
}

pub fn estimate_request(req: &ChatRequest) -> u64 {
    sum(req, 1100, estimate)
}

/// Conservative bound used for reservations. `image_tokens` is the operator's
/// configured maximum charge per image.
pub fn upper_bound_request(req: &ChatRequest, image_tokens: u64) -> u64 {
    sum(req, image_tokens, |s| s.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Role;
    use proptest::prelude::*;

    #[test]
    fn english_is_in_a_sane_range() {
        let t = "The quick brown fox jumps over the lazy dog. It was not amused by this behaviour.";
        let n = estimate(t);
        assert!((15..=30).contains(&n), "{n}"); // about 18 with common BPE vocabularies
        assert_eq!(estimate(""), 0);
    }

    proptest! {
        #[test]
        fn estimate_never_exceeds_upper_bound(s in ".{0,400}") {
            prop_assert!(estimate(&s) <= s.len() as u64);
            let r = ChatRequest { messages: vec![Message::text(Role::User, s)], ..Default::default() };
            prop_assert!(estimate_request(&r) <= upper_bound_request(&r, 1100));
        }
    }
}
