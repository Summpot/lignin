//! Vectorized membership in an arbitrary ASCII character class. The DFA
//! decides whether non-ASCII bytes pass through or require a scalar step.

/// Use the same class encoding as generated and dynamically loaded DFA loops.
const fn ascii_class(bytes: &[u8]) -> [u8; 16] {
    let mut bits = [0; 16];
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        bits[(b & 15) as usize] |= 1 << (b >> 4);
        i += 1;
    }
    bits
}

pub(super) const WS: [u8; 16] = ascii_class(b" \t");
pub(super) const WS_NL: [u8; 16] = ascii_class(b" \t\r\n");
pub(super) const IDENT: [u8; 16] =
    ascii_class(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_");
pub(super) const DIGITS: [u8; 16] = ascii_class(b"0123456789_");
const DECIMAL: [u8; 16] = ascii_class(b"0123456789");

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_feature = "neon"),
    all(target_arch = "wasm32", target_feature = "simd128"),
))]
mod vector {
    // Look up a column by the low nibble, then select one bit by the
    // high nibble. Bytes >= 128 always select zero before inversion.
    const HIGH_BITS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 0, 0, 0, 0, 0, 0, 0, 0];

    /// Each mask bit denotes a stopping lane. Reuse an overlapping final
    /// block to avoid a scalar tail. All overlapping bytes already passed.
    #[inline(always)]
    fn blocks<const N: usize>(bytes: &[u8], mask: impl Fn(&[u8; N]) -> u64) -> usize {
        let (chunks, tail) = bytes.as_chunks::<N>();
        for (i, chunk) in chunks.iter().enumerate() {
            let stop = mask(chunk);
            if stop != 0 {
                return i * N + stop.trailing_zeros() as usize;
            }
        }
        if !tail.is_empty() {
            let stop = mask(bytes.last_chunk().unwrap());
            if stop != 0 {
                return bytes.len() - N + stop.trailing_zeros() as usize;
            }
        }
        bytes.len()
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "ssse3")]
    pub(super) unsafe fn ssse3(bytes: &[u8], bits: &[u8; 16], invert: bool) -> usize {
        use core::arch::x86_64::*;
        // SAFETY: the two tables and each chunk are exactly 16 bytes.
        let columns = unsafe { _mm_loadu_si128(bits.as_ptr().cast()) };
        let high_bits = unsafe { _mm_loadu_si128(HIGH_BITS.as_ptr().cast()) };
        let xor = if invert { u16::MAX } else { 0 };
        blocks::<16>(bytes, |chunk| {
            let b = unsafe { _mm_loadu_si128(chunk.as_ptr().cast()) };
            let hi = _mm_and_si128(_mm_srli_epi16::<4>(b), _mm_set1_epi8(15));
            let member = _mm_and_si128(
                _mm_shuffle_epi8(columns, b),
                _mm_shuffle_epi8(high_bits, hi),
            );
            let zero = _mm_cmpeq_epi8(member, _mm_setzero_si128());
            u64::from(_mm_movemask_epi8(zero) as u16 ^ xor)
        })
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx512bw")]
    pub(super) unsafe fn avx512(bytes: &[u8], bits: &[u8; 16], invert: bool) -> usize {
        use core::arch::x86_64::*;
        // SAFETY: both lookup tables are 16 bytes, loaded unaligned.
        let columns = _mm512_broadcast_i32x4(unsafe { _mm_loadu_si128(bits.as_ptr().cast()) });
        let high_bits =
            _mm512_broadcast_i32x4(unsafe { _mm_loadu_si128(HIGH_BITS.as_ptr().cast()) });
        let xor = if invert { u64::MAX } else { 0 };
        blocks::<64>(bytes, |chunk| {
            // SAFETY: chunk has 64 bytes.
            let b = unsafe { _mm512_loadu_si512(chunk.as_ptr().cast()) };
            let hi = _mm512_and_si512(_mm512_srli_epi16::<4>(b), _mm512_set1_epi8(15));
            _mm512_testn_epi8_mask(
                _mm512_shuffle_epi8(columns, b),
                _mm512_shuffle_epi8(high_bits, hi),
            ) ^ xor
        })
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn avx2(bytes: &[u8], bits: &[u8; 16], invert: bool) -> usize {
        use core::arch::x86_64::*;
        // SAFETY: both lookup tables are 16 bytes, loaded unaligned.
        let columns = _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(bits.as_ptr().cast()) });
        let high_bits =
            _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(HIGH_BITS.as_ptr().cast()) });
        let xor = if invert { u32::MAX } else { 0 };
        blocks::<32>(bytes, |chunk| {
            // SAFETY: chunk has 32 bytes.
            let b = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast()) };
            let hi = _mm256_and_si256(_mm256_srli_epi16::<4>(b), _mm256_set1_epi8(15));
            let member = _mm256_and_si256(
                _mm256_shuffle_epi8(columns, b),
                _mm256_shuffle_epi8(high_bits, hi),
            );
            let zero = _mm256_cmpeq_epi8(member, _mm256_setzero_si256());
            u64::from(_mm256_movemask_epi8(zero) as u32 ^ xor)
        })
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    #[inline]
    pub(super) fn simd128(bytes: &[u8], bits: &[u8; 16], invert: bool) -> usize {
        use core::arch::wasm32::*;
        // SAFETY: the two tables and each chunk are exactly 16 bytes.
        let columns = unsafe { v128_load(bits.as_ptr().cast()) };
        let high_bits = unsafe { v128_load(HIGH_BITS.as_ptr().cast()) };
        let xor = if invert { u16::MAX } else { 0 };
        blocks::<16>(bytes, |chunk| {
            let b = unsafe { v128_load(chunk.as_ptr().cast()) };
            let member = v128_and(
                u8x16_swizzle(columns, v128_and(b, u8x16_splat(15))),
                u8x16_swizzle(high_bits, u8x16_shr(b, 4)),
            );
            u64::from(u8x16_bitmask(u8x16_eq(member, u8x16_splat(0))) ^ xor)
        })
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    #[inline]
    #[target_feature(enable = "neon")]
    pub(super) unsafe fn neon(bytes: &[u8], bits: &[u8; 16], invert: bool) -> usize {
        use core::arch::aarch64::*;
        // SAFETY: the two tables and each chunk are exactly 16 bytes.
        let columns = unsafe { vld1q_u8(bits.as_ptr()) };
        let high_bits = unsafe { vld1q_u8(HIGH_BITS.as_ptr()) };
        let xor = vdupq_n_u8(if invert { 255 } else { 0 });
        blocks::<16>(bytes, |chunk| {
            let b = unsafe { vld1q_u8(chunk.as_ptr()) };
            let member = vandq_u8(
                vqtbl1q_u8(columns, vandq_u8(b, vdupq_n_u8(15))),
                vqtbl1q_u8(high_bits, vshrq_n_u8::<4>(b)),
            );
            let stop = veorq_u8(vceqzq_u8(member), xor);
            if vmaxvq_u8(stop) == 0 {
                return 0;
            }
            // Only the first set bit is needed on the final block.
            let mut lanes = [0; 16];
            unsafe { vst1q_u8(lanes.as_mut_ptr(), stop) };
            1 << (u128::from_le_bytes(lanes).trailing_zeros() / 8)
        })
    }
}

#[inline(always)]
fn stops(b: u8, bits: &[u8; 16], invert: bool) -> bool {
    let member = (u16::from(bits[(b & 15) as usize]) >> (b >> 4)) & 1 != 0;
    member == invert
}

#[inline(always)]
pub(crate) fn scan_class(bytes: &[u8], mut pos: usize, bits: &[u8; 16], invert: bool) -> usize {
    // Most identifiers end within a few more bytes. Probe a short prefix
    // before paying the CPU dispatch and vector setup costs.
    for _ in 0..5 {
        let Some(&next) = bytes.get(pos) else {
            return pos;
        };
        if stops(next, bits, invert) {
            return pos;
        }
        pos += 1;
    }
    let tail = &bytes[pos..];
    #[cfg(target_arch = "x86_64")]
    {
        if tail.len() >= 64 && std::arch::is_x86_feature_detected!("avx512bw") {
            // SAFETY: the CPU supports AVX-512BW and at least one full block remains.
            return pos + unsafe { vector::avx512(tail, bits, invert) };
        }
        if tail.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the CPU supports AVX2 and at least one full block remains.
            return pos + unsafe { vector::avx2(tail, bits, invert) };
        }
        if tail.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
            // SAFETY: the CPU supports SSSE3 and at least one full block remains.
            return pos + unsafe { vector::ssse3(tail, bits, invert) };
        }
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if tail.len() >= 16 {
        // SAFETY: NEON is enabled for the target and a full block remains.
        return pos + unsafe { vector::neon(tail, bits, invert) };
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    if tail.len() >= 16 {
        return pos + vector::simd128(tail, bits, invert);
    }
    if tail.len() >= 16 && !invert {
        return pos + portable(tail, bits);
    }
    pos + scalar(tail, bits, invert)
}

#[inline]
fn scalar(bytes: &[u8], bits: &[u8; 16], invert: bool) -> usize {
    bytes
        .iter()
        .position(|&b| stops(b, bits, invert))
        .unwrap_or(bytes.len())
}

/// Use eight independent byte lanes for common exact classes on targets
/// without byte shuffles. The high bit of each lane is reserved for the
/// comparisons, so additions never carry into the next lane.
fn portable(bytes: &[u8], bits: &[u8; 16]) -> usize {
    fn splat(byte: u8) -> u64 {
        u64::from_le_bytes([byte; 8])
    }

    fn range(ascii: u64, lo: u8, hi: u8) -> u64 {
        ascii.wrapping_add(splat(128 - lo)) & !ascii.wrapping_add(splat(127 - hi))
    }

    fn words(bytes: &[u8], bits: &[u8; 16], mask: impl Fn(u64) -> u64) -> usize {
        let (chunks, tail) = bytes.as_chunks::<8>();
        for (i, chunk) in chunks.iter().enumerate() {
            let word = u64::from_le_bytes(*chunk);
            let accepted = mask(word & splat(127));
            let stop = (word | !accepted) & splat(128);
            if stop != 0 {
                return i * 8 + stop.trailing_zeros() as usize / 8;
            }
        }
        chunks.len() * 8 + scalar(tail, bits, false)
    }

    let digits = |x| range(x, b'0', b'9');
    let with_separator = |x| digits(x) | range(x, b'_', b'_');
    let ws = |x| range(x, b' ', b' ') | range(x, b'\t', b'\t');
    if *bits == IDENT {
        words(bytes, bits, |x| {
            range(x | splat(0x20), b'a', b'z') | with_separator(x)
        })
    } else if *bits == DECIMAL {
        words(bytes, bits, digits)
    } else if *bits == DIGITS {
        words(bytes, bits, with_separator)
    } else if *bits == WS {
        words(bytes, bits, ws)
    } else if *bits == WS_NL {
        words(bytes, bits, |x| {
            range(x, b' ', b' ') | range(x, b'\t', b'\n') | range(x, b'\r', b'\r')
        })
    } else {
        scalar(bytes, bits, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_scans_match_exact_classes_in_every_lane() {
        for (bits, fill) in [
            (WS, b' '),
            (WS_NL, b'\n'),
            (IDENT, b'A'),
            (DIGITS, b'_'),
            (DECIMAL, b'9'),
            (ascii_class(b"abc"), b'b'),
        ] {
            for byte in 0..=255 {
                for lane in 0..23 {
                    let mut data = [fill; 23];
                    data[lane] = byte;
                    assert_eq!(portable(&data, &bits), scalar(&data, &bits, false));
                }
            }
        }
    }

    #[test]
    fn every_byte_and_lane_matches_scalar_in_both_polarities() {
        let bits = [
            0x53, 0x61, 0x72, 0x98, 0xc3, 0x75, 0xe9, 0x9c, 0xef, 0xff, 0x00, 0x2d, 0x8c, 0xa2,
            0xe1, 0x4c,
        ];
        for invert in [false, true] {
            let fill = if invert { 10 } else { 9 };
            for byte in 0..=255 {
                for lane in 0..64 {
                    let mut data = [fill; 156];
                    let start = (lane % 7) + 1;
                    data[start + 64 + lane] = byte;
                    let expected = scalar(&data[start..], &bits, invert);
                    assert_eq!(scan_class(&data, start, &bits, invert), start + expected);
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("avx2") {
                        // Exercise AVX2 even on hosts dispatching to AVX-512.
                        let got = unsafe { vector::avx2(&data[start..], &bits, invert) };
                        assert_eq!(got, expected);
                    }
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("ssse3") {
                        let got = unsafe { vector::ssse3(&data[start..], &bits, invert) };
                        assert_eq!(got, expected);
                    }
                }
            }
            for len in 0..=130 {
                let mut data = [fill; 130];
                assert_eq!(scan_class(&data[..len], 0, &bits, invert), len);
                if len != 0 {
                    data[len - 1] = if invert { 9 } else { 10 };
                    assert_eq!(scan_class(&data[..len], 0, &bits, invert), len - 1);
                }
            }
        }
    }
}
