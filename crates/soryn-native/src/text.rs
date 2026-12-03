//! Text-extraction kernel: whitespace-delimited token scanning.
//!
//! Oracle contract: a token is a maximal run of non-delimiter bytes;
//! delimiters are space (0x20) and the ASCII control whitespace set
//! 0x09–0x0D (tab, LF, VT, FF, CR). The kernel emits the byte offset of
//! every token start, up to the caller's capacity, and returns the number
//! of offsets written. The NASM kernel in `native/kernels/text/` computes
//! a delimiter bitmask per 32-byte block and derives token starts by bit
//! twiddling; it must match the oracle bitwise.

/// Byte offset of each token start, up to `out.len()`; returns the number
/// of offsets written.
pub fn scan_tokens_scalar(data: &[u8], out: &mut [u32]) -> usize {
    let cap = out.len();
    let mut count = 0usize;
    let mut in_token = false;
    for (i, &byte) in data.iter().enumerate() {
        let delim = is_delim(byte);
        if !delim && !in_token {
            if count == cap {
                return count;
            }
            out[count] = i as u32;
            count += 1;
        }
        in_token = !delim;
    }
    count
}

#[inline]
pub(crate) fn is_delim(byte: u8) -> bool {
    byte == b' ' || (0x09..=0x0D).contains(&byte)
}

/// Layer-2 mirror of the NASM kernel's structure: a delimiter bitmask per
/// 32-byte block, token starts as `~mask & ((mask << 1) | carry)`, then a
/// per-bit emit loop. Pure Rust, so it runs in every build; bitwise
/// identical to the oracle by construction.
pub fn scan_tokens_mirror(data: &[u8], out: &mut [u32]) -> usize {
    let cap = out.len();
    let mut count = 0usize;
    // 1 = the byte before the buffer is a virtual delimiter.
    let mut carry: u32 = 1;
    let mut off = 0usize;

    let mut block_start = 0usize;
    while data.len() - block_start >= 32 {
        let block = &data[block_start..block_start + 32];
        let mut mask = 0u32;
        for (i, &byte) in block.iter().enumerate() {
            if is_delim(byte) {
                mask |= 1 << i;
            }
        }
        let starts = !mask & ((mask << 1) | carry);
        let mut remaining_starts = starts;
        while remaining_starts != 0 {
            let idx = remaining_starts.trailing_zeros() as usize;
            if count == cap {
                return count;
            }
            out[count] = (block_start + idx) as u32;
            count += 1;
            remaining_starts &= remaining_starts - 1;
        }
        carry = mask >> 31;
        off = block_start + 32;
        block_start = off;
    }

    // Tail (< 32 bytes): the same per-byte rule the asm tail loop uses,
    // with `in_token` seeded from the last block's carry bit.
    let mut in_token = carry == 0;
    for (i, &byte) in data[off..].iter().enumerate() {
        let delim = is_delim(byte);
        if !delim && !in_token {
            if count == cap {
                return count;
            }
            out[count] = (off + i) as u32;
            count += 1;
        }
        in_token = !delim;
    }
    count
}

/// Token scan, dispatched to the NASM kernel when linked and supported.
pub fn scan_tokens(data: &[u8], out: &mut [u32]) -> usize {
    #[cfg(feature = "simd-nasm")]
    {
        if super::simd_available() {
            // SAFETY: reads exactly `data.len()` bytes, writes at most
            // `out.len()` u32s — the kernel's contract caps stores at the
            // capacity argument.
            return unsafe {
                super::raw::soryn_scan_tokens_avx2(
                    data.as_ptr(),
                    data.len(),
                    out.as_mut_ptr(),
                    out.len(),
                )
            };
        }
    }
    scan_tokens_scalar(data, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_matches_hand_worked_examples() {
        let mut out = [0u32; 16];
        assert_eq!(scan_tokens_scalar(b"", &mut out), 0);
        assert_eq!(scan_tokens_scalar(b"   ", &mut out), 0);
        let n = scan_tokens_scalar(b"hello world", &mut out);
        assert_eq!(n, 2);
        assert_eq!(&out[..n], &[0, 6]);
        // Delimiter set: every ASCII whitespace variant splits.
        let n = scan_tokens_scalar(b"a\tb\nc\rd\x0be\x0cf", &mut out);
        assert_eq!(n, 6);
        // Leading delimiters do not emit an offset for position 0.
        let n = scan_tokens_scalar(b"  lead", &mut out);
        assert_eq!(n, 1);
        assert_eq!(out[0], 2);
    }

    #[test]
    fn capacity_is_honored() {
        let text = b"a b c d";
        let mut out = [0u32; 2];
        assert_eq!(scan_tokens_scalar(text, &mut out), 2);
        assert_eq!(&out, &[0, 2]);
        let mut none = [0u32; 0];
        assert_eq!(scan_tokens_scalar(text, &mut none), 0);
    }
}
