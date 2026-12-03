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

// ---------------------------------------------------------------------------
// Embedding post-processing (shared by the feature-gated ONNX encoder)
// ---------------------------------------------------------------------------

/// Mean pooling over an encoder's token states: a weighted average of
/// the per-token hidden vectors, where the attention mask (1 = real
/// token, 0 = padding) picks which states count. This is the pooling
/// sentence-transformers applies before cosine similarity.
///
/// `hidden` is the flattened `[1, tokens, hidden_size]` output of a
/// BERT-style encoder (batch 1), `mask` is the per-token attention
/// mask. Tokens with a zero mask contribute nothing; an empty or
/// zeroed mask yields a zero vector, which the index scores as 0.
pub fn mean_pool(hidden: &[f32], mask: &[f32], hidden_size: usize) -> Vec<f32> {
    if hidden_size == 0 || !hidden.len().is_multiple_of(hidden_size) {
        // Shape contract violated: a zero vector is the honest answer —
        // it scores 0 against everything instead of a wrong match.
        return vec![0.0; hidden_size];
    }
    let tokens = hidden.len() / hidden_size;
    let mut pooled = vec![0.0_f32; hidden_size];
    let mut total_weight = 0.0_f32;
    for token in 0..tokens {
        let weight = mask.get(token).copied().unwrap_or(1.0);
        total_weight += weight;
        for (dim, slot) in pooled.iter_mut().enumerate() {
            *slot += weight * hidden[token * hidden_size + dim];
        }
    }
    if total_weight > 0.0 {
        for value in &mut pooled {
            *value /= total_weight;
        }
    }
    pooled
}

/// L2-normalize a vector in place; a zero vector stays zero (it is
/// orthogonal to everything, so the index filters it out).
pub fn l2_normalize(vector: &mut [f32]) {
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in vector {
            *value /= norm;
        }
    }
}

#[cfg(test)]
mod pooling_tests {
    use super::{l2_normalize, mean_pool};

    #[test]
    fn mean_pool_ignores_padding_tokens() {
        // Two tokens of [1, 1] and [3, 3], one padding token of [100,
        // 100]: the padding must not drag the mean.
        let hidden = [1.0, 1.0, 3.0, 3.0, 100.0, 100.0];
        let mask = [1.0, 1.0, 0.0];
        let pooled = mean_pool(&hidden, &mask, 2);
        assert_eq!(pooled, vec![2.0, 2.0]);
    }

    #[test]
    fn mean_pool_without_mask_averages_everything() {
        let hidden = [2.0, 0.0, 4.0, 6.0];
        let pooled = mean_pool(&hidden, &[], 2);
        assert_eq!(pooled, vec![3.0, 3.0]);
    }

    #[test]
    fn mean_pool_all_padding_yields_zero_vector() {
        let pooled = mean_pool(&[5.0, 5.0, 5.0], &[0.0, 0.0, 0.0], 1);
        assert_eq!(pooled, vec![0.0]);
    }

    #[test]
    fn mean_pool_bad_shape_yields_zero_vector_not_garbage() {
        // hidden_size that does not divide the buffer length.
        let pooled = mean_pool(&[1.0, 2.0, 3.0], &[1.0, 1.0], 2);
        assert_eq!(pooled, vec![0.0, 0.0]);
    }

    #[test]
    fn l2_normalize_unit_and_zero() {
        let mut vector = vec![3.0, 4.0];
        l2_normalize(&mut vector);
        assert_eq!(vector, vec![0.6, 0.8]);

        let mut zero = vec![0.0, 0.0];
        l2_normalize(&mut zero);
        assert_eq!(zero, vec![0.0, 0.0]);
    }
}
