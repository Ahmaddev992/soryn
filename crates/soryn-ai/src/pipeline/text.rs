//! GPT-2-style pre-tokenization plus a greedy longest-match vocab
//! tokenizer — pure Rust, no deps.
//!
//! The real Whisper path uses the `tokenizers` crate with the model's
//! `tokenizer.json` (feature `transcribe`). This module exists so the
//! default-CI tokenizer round-trip test runs against a fixture vocab
//! with zero downloads, and so byte-level pre-tokenization is shared
//! with the real path.

use std::collections::HashMap;

/// GPT-2-style pre-tokenization without a regex engine: split text into
/// runs of letters, runs of digits, and runs of other non-space
/// characters (GPT-2's pattern classifies them separately, which is what
/// makes byte-level BPE merges stable across vocabularies). A single
/// space that separates two pieces attaches to the start of the
/// following piece ("hello world" → `["hello", " world"]`) — the GPT-2
/// vocabulary convention this fixture tokenizer mirrors.
pub fn pretokenize(text: &str) -> Vec<String> {
    fn class_of(c: char) -> u8 {
        if c.is_alphabetic() {
            0
        } else if c.is_numeric() {
            1
        } else {
            2
        }
    }

    let mut pieces = Vec::new();
    let mut current = String::new();
    let mut pending_space = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            if !current.is_empty() {
                pieces.push(std::mem::take(&mut current));
            }
            pending_space = true;
            continue;
        }
        let class = class_of(c);
        if pending_space {
            current.push(' ');
            pending_space = false;
        }
        current.push(c);
        while let Some(&next) = chars.peek() {
            if next.is_whitespace() || class_of(next) != class {
                break;
            }
            current.push(next);
            chars.next();
        }
        pieces.push(std::mem::take(&mut current));
    }
    pieces
}

/// Greedy longest-match encoding of pre-tokenized text against a fixture
/// vocabulary (`token -> id`, GPT-2 convention: leading space attaches
/// to the following piece). Tokens not covered by the vocabulary are
/// dropped — this is a test seam, not a production fallback.
pub fn greedy_vocab_encode(pieces: &[String], vocab: &HashMap<String, u32>) -> Vec<u32> {
    let mut ids = Vec::new();
    for piece in pieces {
        let bytes = piece.as_bytes();
        let mut start = 0;
        while start < bytes.len() {
            let mut matched = None;
            for len in (1..=bytes.len() - start).rev() {
                let candidate = String::from_utf8_lossy(&bytes[start..start + len]).to_string();
                if let Some(&id) = vocab.get(&candidate) {
                    matched = Some(id);
                    start += len;
                    break;
                }
            }
            match matched {
                Some(id) => ids.push(id),
                // No vocab entry covers this byte: skip one byte rather
                // than loop forever.
                None => start += 1,
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_vocab() -> HashMap<String, u32> {
        [
            (" hello", 1),
            (" world", 2),
            ("hello", 3),
            ("world", 4),
            (",", 5),
            ("2024", 6),
            (":", 7),
            (" invoice", 8),
        ]
        .into_iter()
        .map(|(token, id)| (token.to_owned(), id))
        .collect()
    }

    #[test]
    fn round_trip_through_the_fixture_vocab() {
        let vocab = fixture_vocab();
        let text = "hello world, 2024: invoice";
        let pieces = pretokenize(text);
        let ids = greedy_vocab_encode(&pieces, &vocab);
        // "hello"→3, " world"→2, ","→5, " 2024" degrades to "2024"→6
        // (the fixture vocab has no spaced digits), ":"→7, " invoice"→8.
        assert_eq!(ids, vec![3, 2, 5, 6, 7, 8]);
    }

    #[test]
    fn pretokenize_groups_letters_numbers_and_other_runs() {
        let pieces = pretokenize("invoice-2024 total:  2x");
        assert_eq!(
            pieces,
            vec!["invoice", "-", "2024", " total", ":", " 2", "x"]
        );
    }

    #[test]
    fn leading_space_becomes_part_of_the_piece() {
        // GPT-2 convention exercised through the piece boundary: the
        // second word carries its leading space so " hello" and "hello"
        // are distinct vocabulary entries.
        let pieces = pretokenize("hello world");
        assert_eq!(pieces, vec!["hello", " world"]);
        let vocab = fixture_vocab();
        let ids = greedy_vocab_encode(&pieces, &vocab);
        assert_eq!(ids, vec![3, 2]);
    }

    #[test]
    fn unknown_bytes_are_dropped_not_panicked_on() {
        let vocab = HashMap::new();
        let ids = greedy_vocab_encode(&pretokenize("???"), &vocab);
        assert!(ids.is_empty());
    }
}
