//! How much of a model's context a request takes, and the compressed form of long bodies.

use crate::decision::DecisionInput;
use anyhow::Result;
use keryx_consensus_core::config::params::{
    CERNO_27B_MODEL_ID, INFERENCE_PRICE_MIN_TOKENS_H19, Lineup, safe_prompt_len,
};
use keryx_verifiable_inference::decision::CERNO_REPEAT_CHARS;
use std::io::{Read, Write};
use zeroize::Zeroizing;

/// Bytes per token in tenths, for ordinary text on the H18 models.
const BYTES_PER_TOKEN_X10: usize = 23;
/// Tokens the template of a decision adds to each option, at most.
const OPTION_TOKENS: usize = 8;
/// Letters and digits past which a run without a break is not read as words.
const LONG_RUN: usize = 30;
const COMPRESSED_MAGIC: [u8; 4] = [0x00, b'K', b'Z', 0x01];
const MAX_INFLATED_LEN: u64 = 2 << 20;

/// Tokens left for the prompt of `tier` under `max_tokens`.
pub(crate) fn prompt_tokens(tier: u8, max_tokens: u32, lineup: Lineup) -> usize {
    safe_prompt_len(tier, max_tokens, lineup).unwrap_or_default() as usize
}

/// Longest chat prompt, in bytes, sent for `tier` under `max_tokens`. From H19 only its tokens count.
pub(crate) fn chat_prompt_limit(tier: u8, max_tokens: u32, lineup: Lineup) -> usize {
    match lineup {
        Lineup::H19 => usize::MAX,
        _ => prompt_tokens(tier, max_tokens, lineup) * BYTES_PER_TOKEN_X10 / 10,
    }
}

/// Whether a chat prompt fits `tier` under `max_tokens`, with `reserve` bytes to spare.
pub(crate) fn chat_prompt_fits(prompt: &str, tier: u8, max_tokens: u32, reserve: usize, lineup: Lineup) -> bool {
    prompt.len().saturating_add(reserve) <= chat_prompt_limit(tier, max_tokens, lineup)
        && token_estimate(prompt, lineup) + reserve <= prompt_tokens(tier, max_tokens, lineup)
}

/// Prompt tokens a request announces for an estimate of `tokens`: at least the paid minimum, at
/// most what the context holds next to the answer.
pub(crate) fn announced_tokens(tokens: usize, tier: u8, max_tokens: u32) -> u32 {
    let room = prompt_tokens(tier, max_tokens, Lineup::H19).max(1);
    tokens.max(INFERENCE_PRICE_MIN_TOKENS_H19 as usize).min(room) as u32
}

/// Tokens a text takes at most, or close to it, with any model of `lineup`.
pub(crate) fn token_estimate(text: &str, lineup: Lineup) -> usize {
    match lineup {
        Lineup::H19 => token_estimate_h19(text),
        _ => token_estimate_h18(text),
    }
}

fn token_estimate_h18(text: &str) -> usize {
    let mut tenths = 0;
    let mut chars = text.chars().peekable();
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        tenths += match c {
            'a'..='z' if previous.is_ascii_alphabetic() => 5,
            'A'..='Z' if previous.is_ascii_alphabetic() => 7,
            ' ' if chars.peek().is_some_and(char::is_ascii_alphabetic) => 0,
            ' ' if previous == ' ' => 3,
            '\0'..='\x7f' => 10,
            '\u{80}'..='\u{24f}' => 15,
            '\u{250}'..='\u{7ff}' => 10,
            '\u{3400}'..='\u{9fff}' => 21,
            '\u{800}'..='\u{ffff}' => 27,
            _ => 30,
        };
        previous = c;
    }
    tenths / 10
}

/// MUST match `token_estimate` of the node CLI and the web wallet.
fn token_estimate_h19(text: &str) -> usize {
    #[derive(PartialEq)]
    enum Last {
        Start,
        Lower,
        Upper,
        Digit,
        Space,
        Line,
        Sign,
        Other,
    }
    let word = |n: usize| match n {
        0 => 0,
        1..=14 => 10 + n.saturating_sub(4),
        _ => 5 * n,
    };
    let run = |cost: usize, len: usize| if len > LONG_RUN { cost.max(9 * len) } else { cost };
    // in tenths of a token
    let (mut tenths, mut letters, mut len, mut cost, mut last) = (0, 0, 0, 0, Last::Start);
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            if c.is_ascii_digit() || (c.is_ascii_uppercase() && last == Last::Lower) {
                cost += word(letters);
                letters = 0;
            }
            if c.is_ascii_digit() {
                cost += 10;
            } else {
                letters += 1;
            }
            len += 1;
            last = match c {
                '0'..='9' => Last::Digit,
                'A'..='Z' => Last::Upper,
                _ => Last::Lower,
            };
            continue;
        }
        tenths += run(cost + word(letters), len);
        (letters, len, cost) = (0, 0, 0);
        (tenths, last) = match c {
            ' ' => (tenths + if matches!(last, Last::Space | Last::Line) { 2 } else { 0 }, Last::Space),
            '\n' | '\t' | '\r' => (tenths + if last == Last::Line { 3 } else { 8 }, Last::Line),
            '\0'..='\x7f' => (tenths + if last == Last::Sign { 6 } else { 9 }, Last::Sign),
            '\u{80}'..='\u{24f}' | '\u{900}'..='\u{ffff}' => (tenths + 12, Last::Other),
            '\u{250}'..='\u{58f}' => (tenths + 8, Last::Other),
            '\u{590}'..='\u{8ff}' => (tenths + 11, Last::Other),
            _ => (tenths + 30, Last::Other),
        };
    }
    tenths += run(cost + word(letters), len);
    (tenths * 12).div_ceil(100).min(text.len())
}

/// Tokens the prompt of a decision takes on `tier` from H19, its template left out.
pub(crate) fn decision_tokens(decision: &DecisionInput, tier: u8) -> usize {
    let (mut tokens, mut chars) = (decision.options.len() * OPTION_TOKENS, 0);
    for text in decision.text_parts() {
        tokens += token_estimate_h19(text);
        chars += text.chars().count();
    }
    // This model reads a short request twice.
    let repeats = Lineup::H19.tiers().get(usize::from(tier)).is_some_and(|t| t.model_id == CERNO_27B_MODEL_ID);
    if repeats && chars <= CERNO_REPEAT_CHARS { 2 * tokens } else { tokens }
}

/// `plain` as raw DEFLATE behind the compression magic.
pub(crate) fn deflate(plain: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let mut packed = Vec::with_capacity(plain.len());
    packed.extend_from_slice(&COMPRESSED_MAGIC);
    let mut encoder = flate2::write::DeflateEncoder::new(packed, flate2::Compression::best());
    encoder.write_all(plain)?;
    Ok(Zeroizing::new(encoder.finish()?))
}

/// `body` inflated when it carries the compression magic, cut at the cap.
pub(crate) fn inflate(body: Vec<u8>) -> Vec<u8> {
    let Some(deflated) = body.strip_prefix(&COMPRESSED_MAGIC[..]) else { return body };
    let mut out = Vec::new();
    match flate2::read::DeflateDecoder::new(deflated).take(MAX_INFLATED_LEN).read_to_end(&mut out) {
        Err(_) if out.is_empty() => body,
        _ => out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dense_text_is_counted_by_its_tokens() {
        // Most tokens measured for 12,000 bytes of each, over the chat models of the H18 lineup.
        let repeated = |unit: &str| unit.repeat(12_000 / unit.len());
        for (text, measured) in [
            (repeated("8274619305"), 12_000),
            (repeated("4821.0935,17.2204\n"), 11_900),
            (repeated("a b "), 6_000),
            (repeated("a\n\n\tb "), 10_000),
            (repeated("#$%^&*()[]{}"), 11_500),
        ] {
            assert!(token_estimate(&text, Lineup::H18) * 100 >= measured * 98, "{:?}", &text[..20]);
        }
        let digits = "7".repeat(40_000);
        assert!(digits.len() < chat_prompt_limit(2, 256, Lineup::H18));
        assert!(!chat_prompt_fits(&digits, 2, 256, 0, Lineup::H18));
        assert!(chat_prompt_fits(&digits[..30_000], 2, 256, 0, Lineup::H18));
        // Ordinary text keeps most of the room.
        let words = "The quick brown fox jumps over the lazy dog near the river bank. ".repeat(920);
        assert!(words.len() > 59_000 && chat_prompt_fits(&words, 2, 256, 256, Lineup::H18));
        // H19 doubles the context.
        assert!(chat_prompt_fits(&digits, 2, 256, 0, Lineup::H19));
        assert!(!chat_prompt_fits(&"7".repeat(70_000), 2, 256, 0, Lineup::H19));
        assert!(chat_prompt_fits(&words.repeat(3), 2, 256, 256, Lineup::H19));
    }

    #[test]
    fn h19_estimates_match_the_other_wallets() {
        for (text, tokens) in [
            ("", 0),
            ("Hello, world!", 5),
            ("fn main() {\n    let parsedOptions = 42;\n}", 18),
            ("Quelle est la capitale de la France ?", 11),
            ("日本語のテキスト", 12),
            (&"deadbeef".repeat(8), 64),
        ] {
            assert_eq!(token_estimate(text, Lineup::H19), tokens, "{text}");
        }
        let decision = |state: &str| -> DecisionInput {
            serde_json::from_value(json!({
                "type": "choice", "state": state, "options": [{"key": "a"}, {"key": "b"}],
            }))
            .unwrap()
        };
        let short = decision("Hello, world!");
        assert_eq!((decision_tokens(&short, 1), decision_tokens(&short, 3)), (23, 46));
        let long = decision(&"word ".repeat(3_000));
        assert_eq!(decision_tokens(&long, 1), decision_tokens(&long, 3));
    }

    #[test]
    fn announces_the_paid_minimum_and_no_more_than_the_context() {
        assert_eq!(announced_tokens(12, 2, 256), 1_000);
        assert_eq!(announced_tokens(5_000, 2, 256), 5_000);
        assert_eq!(announced_tokens(1_000_000, 2, 4_096) as usize, prompt_tokens(2, 4_096, Lineup::H19));
    }

    #[test]
    fn compressed_bodies_round_trip() {
        let text = "a long answer ".repeat(200).into_bytes();
        let packed = deflate(&text).unwrap().to_vec();
        assert!(packed.starts_with(&COMPRESSED_MAGIC) && packed.len() < text.len() / 10);
        assert_eq!(inflate(packed), text);
        assert_eq!(inflate(b"plain".to_vec()), b"plain");
        assert_eq!(inflate(COMPRESSED_MAGIC.to_vec()), COMPRESSED_MAGIC);
    }
}
