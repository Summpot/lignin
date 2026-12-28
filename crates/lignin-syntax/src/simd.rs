//! Seven SIMD scans with the same progress and stopping rules across all three backends. Native
//! builds use AVX2, NEON or branchless SWAR and expose a C ABI for the Cranelift JIT.

#[inline(always)]
fn swar_eq_byte(word: u64, byte: u8) -> u64 {
    let splat = (byte as u64).wrapping_mul(0x0101_0101_0101_0101);
    let x = word ^ splat;
    // Adding 0x7F to the low seven bits yields at most 0xFE, so the zero test cannot carry into
    // an adjacent byte.
    let low7 = x & 0x7F7F_7F7F_7F7F_7F7F;
    let non_zero = (low7.wrapping_add(0x7F7F_7F7F_7F7F_7F7F) | x) & 0x8080_8080_8080_8080;
    non_zero ^ 0x8080_8080_8080_8080
}

/// Tests each byte against the inclusive range `[lo, hi]`. All eight bytes must be ASCII.
#[inline(always)]
fn swar_in_ascii_range(word: u64, lo: u8, hi: u8) -> u64 {
    let ge_lo = word.wrapping_add((128u8 - lo) as u64 * 0x0101_0101_0101_0101);
    let le_hi = word.wrapping_add((127u8 - hi) as u64 * 0x0101_0101_0101_0101);
    ge_lo & !le_hi & 0x8080_8080_8080_8080
}

#[inline(always)]
fn first_zero_lane(ok_mask: u64) -> usize {
    let fail = !ok_mask & 0x8080_8080_8080_8080;
    #[cfg(target_endian = "little")]
    {
        (fail.trailing_zeros() as usize) >> 3
    }
    #[cfg(target_endian = "big")]
    {
        (fail.leading_zeros() as usize) >> 3
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_ascii_ws_avx2(bytes: &[u8], mut pos: usize) -> usize {
    use core::arch::x86_64::*;
    let len = bytes.len();
    let v_sp = _mm256_set1_epi8(b' ' as i8);
    let v_tb = _mm256_set1_epi8(b'\t' as i8);
    while pos + 32 <= len {
        let chunk = unsafe { _mm256_loadu_si256(bytes.as_ptr().add(pos) as *const __m256i) };
        let ok = _mm256_or_si256(_mm256_cmpeq_epi8(chunk, v_sp), _mm256_cmpeq_epi8(chunk, v_tb));
        let mask = _mm256_movemask_epi8(ok) as u32;
        if mask == u32::MAX {
            pos += 32;
        } else {
            return pos + (!mask).trailing_zeros() as usize;
        }
    }
    pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_ascii_ws_nl_avx2(bytes: &[u8], mut pos: usize) -> usize {
    use core::arch::x86_64::*;
    let len = bytes.len();
    let v_sp = _mm256_set1_epi8(b' ' as i8);
    let v_tb = _mm256_set1_epi8(b'\t' as i8);
    let v_cr = _mm256_set1_epi8(b'\r' as i8);
    let v_lf = _mm256_set1_epi8(b'\n' as i8);
    while pos + 32 <= len {
        let chunk = unsafe { _mm256_loadu_si256(bytes.as_ptr().add(pos) as *const __m256i) };
        let ok = _mm256_or_si256(
            _mm256_or_si256(_mm256_cmpeq_epi8(chunk, v_sp), _mm256_cmpeq_epi8(chunk, v_tb)),
            _mm256_or_si256(_mm256_cmpeq_epi8(chunk, v_cr), _mm256_cmpeq_epi8(chunk, v_lf)),
        );
        let mask = _mm256_movemask_epi8(ok) as u32;
        if mask == u32::MAX {
            pos += 32;
        } else {
            return pos + (!mask).trailing_zeros() as usize;
        }
    }
    pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_ascii_ident_avx2(bytes: &[u8], mut pos: usize) -> usize {
    use core::arch::x86_64::*;
    let len = bytes.len();
    let v_0_m1 = _mm256_set1_epi8((b'0' - 1) as i8);
    let v_9_p1 = _mm256_set1_epi8((b'9' + 1) as i8);
    let v_a_m1 = _mm256_set1_epi8((b'a' - 1) as i8);
    let v_z_p1 = _mm256_set1_epi8((b'z' + 1) as i8);
    let v_ua_m1 = _mm256_set1_epi8((b'A' - 1) as i8);
    let v_uz_p1 = _mm256_set1_epi8((b'Z' + 1) as i8);
    let v_us = _mm256_set1_epi8(b'_' as i8);
    while pos + 32 <= len {
        let chunk = unsafe { _mm256_loadu_si256(bytes.as_ptr().add(pos) as *const __m256i) };
        let is_dig = _mm256_and_si256(_mm256_cmpgt_epi8(chunk, v_0_m1), _mm256_cmpgt_epi8(v_9_p1, chunk));
        let is_lo = _mm256_and_si256(_mm256_cmpgt_epi8(chunk, v_a_m1), _mm256_cmpgt_epi8(v_z_p1, chunk));
        let is_hi = _mm256_and_si256(_mm256_cmpgt_epi8(chunk, v_ua_m1), _mm256_cmpgt_epi8(v_uz_p1, chunk));
        let is_us = _mm256_cmpeq_epi8(chunk, v_us);
        let ok = _mm256_or_si256(_mm256_or_si256(is_dig, is_us), _mm256_or_si256(is_lo, is_hi));
        let mask = _mm256_movemask_epi8(ok) as u32;
        if mask == u32::MAX {
            pos += 32;
        } else {
            return pos + (!mask).trailing_zeros() as usize;
        }
    }
    pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_ascii_digits_avx2(bytes: &[u8], mut pos: usize) -> usize {
    use core::arch::x86_64::*;
    let len = bytes.len();
    let v_0_m1 = _mm256_set1_epi8((b'0' - 1) as i8);
    let v_9_p1 = _mm256_set1_epi8((b'9' + 1) as i8);
    let v_us = _mm256_set1_epi8(b'_' as i8);
    while pos + 32 <= len {
        let chunk = unsafe { _mm256_loadu_si256(bytes.as_ptr().add(pos) as *const __m256i) };
        let is_dig = _mm256_and_si256(_mm256_cmpgt_epi8(chunk, v_0_m1), _mm256_cmpgt_epi8(v_9_p1, chunk));
        let ok = _mm256_or_si256(is_dig, _mm256_cmpeq_epi8(chunk, v_us));
        let mask = _mm256_movemask_epi8(ok) as u32;
        if mask == u32::MAX {
            pos += 32;
        } else {
            return pos + (!mask).trailing_zeros() as usize;
        }
    }
    pos
}

/// Skips horizontal whitespace `[ \t]` and stops before `\r` or `\n`.
#[inline(always)]
pub fn scan_ascii_ws(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    #[cfg(target_arch = "x86_64")]
    if len.saturating_sub(pos) >= 32 && std::arch::is_x86_feature_detected!("avx2") {
        pos = unsafe { scan_ascii_ws_avx2(bytes, pos) };
    }
    while pos + 8 <= len {
        let word = u64::from_ne_bytes(bytes[pos..pos + 8].try_into().unwrap());
        let ok = swar_eq_byte(word, b' ') | swar_eq_byte(word, b'\t');
        if ok == 0x8080_8080_8080_8080 {
            pos += 8;
        } else {
            return pos + first_zero_lane(ok);
        }
    }
    while pos < len {
        let b = bytes[pos];
        if b == b' ' || b == b'\t' {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

/// Skips spaces, tabs and line breaks `[ \t\r\n]`.
#[inline(always)]
pub fn scan_ascii_ws_nl(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    #[cfg(target_arch = "x86_64")]
    if len.saturating_sub(pos) >= 32 && std::arch::is_x86_feature_detected!("avx2") {
        pos = unsafe { scan_ascii_ws_nl_avx2(bytes, pos) };
    }
    while pos + 8 <= len {
        let word = u64::from_ne_bytes(bytes[pos..pos + 8].try_into().unwrap());
        let ok = swar_eq_byte(word, b' ')
            | swar_eq_byte(word, b'\t')
            | swar_eq_byte(word, b'\r')
            | swar_eq_byte(word, b'\n');
        if ok == 0x8080_8080_8080_8080 {
            pos += 8;
        } else {
            return pos + first_zero_lane(ok);
        }
    }
    while pos < len {
        let b = bytes[pos];
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

/// Skips ASCII identifier bytes `[a-zA-Z0-9_]`. The DFA handles non-ASCII input.
#[inline(always)]
pub fn scan_ascii_ident(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    #[cfg(target_arch = "x86_64")]
    if len.saturating_sub(pos) >= 32 && std::arch::is_x86_feature_detected!("avx2") {
        pos = unsafe { scan_ascii_ident_avx2(bytes, pos) };
    }
    while pos + 8 <= len {
        let word = u64::from_ne_bytes(bytes[pos..pos + 8].try_into().unwrap());
        let non_ascii = word & 0x8080_8080_8080_8080;
        let ascii_word = word & 0x7F7F_7F7F_7F7F_7F7F;
        let ok = (swar_in_ascii_range(ascii_word, b'a', b'z')
            | swar_in_ascii_range(ascii_word, b'A', b'Z')
            | swar_in_ascii_range(ascii_word, b'0', b'9')
            | swar_eq_byte(ascii_word, b'_'))
            & !non_ascii;
        if ok == 0x8080_8080_8080_8080 {
            pos += 8;
        } else {
            return pos + first_zero_lane(ok);
        }
    }
    while pos < len {
        let b = bytes[pos];
        if b.is_ascii_alphanumeric() || b == b'_' {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

/// Skips ASCII digits and underscores `[0-9_]`.
#[inline(always)]
pub fn scan_ascii_digits(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    #[cfg(target_arch = "x86_64")]
    if len.saturating_sub(pos) >= 32 && std::arch::is_x86_feature_detected!("avx2") {
        pos = unsafe { scan_ascii_digits_avx2(bytes, pos) };
    }
    while pos + 8 <= len {
        let word = u64::from_ne_bytes(bytes[pos..pos + 8].try_into().unwrap());
        let non_ascii = word & 0x8080_8080_8080_8080;
        let ascii_word = word & 0x7F7F_7F7F_7F7F_7F7F;
        let ok = (swar_in_ascii_range(ascii_word, b'0', b'9') | swar_eq_byte(ascii_word, b'_'))
            & !non_ascii;
        if ok == 0x8080_8080_8080_8080 {
            pos += 8;
        } else {
            return pos + first_zero_lane(ok);
        }
    }
    while pos < len {
        let b = bytes[pos];
        if b.is_ascii_digit() || b == b'_' {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

/// Returns the first index of `b1`, or `bytes.len()` at end of input.
#[inline(always)]
pub fn scan_until_byte(bytes: &[u8], pos: usize, b1: u8) -> usize {
    if pos >= bytes.len() {
        return bytes.len();
    }
    match memchr::memchr(b1, &bytes[pos..]) {
        Some(rel) => pos + rel,
        None => bytes.len(),
    }
}

/// Scans to the first `b1` or `b2`, or to the end of input.
#[inline(always)]
pub fn scan_until_any2(bytes: &[u8], pos: usize, b1: u8, b2: u8) -> usize {
    if pos >= bytes.len() {
        return bytes.len();
    }
    match memchr::memchr2(b1, b2, &bytes[pos..]) {
        Some(rel) => pos + rel,
        None => bytes.len(),
    }
}

/// Scans to the first `b1`, `b2` or `b3`, or to the end of input.
#[inline(always)]
pub fn scan_until_any3(bytes: &[u8], pos: usize, b1: u8, b2: u8, b3: u8) -> usize {
    if pos >= bytes.len() {
        return bytes.len();
    }
    match memchr::memchr3(b1, b2, b3, &bytes[pos..]) {
        Some(rel) => pos + rel,
        None => bytes.len(),
    }
}

// =========================================================================
// C ABI exports for the Cranelift JIT.
// =========================================================================

#[inline]
unsafe fn slice_from_raw<'a>(ptr: *const u8, len: u32) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(ptr, len as usize) }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_ascii_ws(ptr: *const u8, len: u32, pos: u32) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_ascii_ws(bytes, pos as usize) as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_ascii_ws_nl(ptr: *const u8, len: u32, pos: u32) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_ascii_ws_nl(bytes, pos as usize) as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_ascii_ident(ptr: *const u8, len: u32, pos: u32) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_ascii_ident(bytes, pos as usize) as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_ascii_digits(ptr: *const u8, len: u32, pos: u32) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_ascii_digits(bytes, pos as usize) as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_until_byte(
    ptr: *const u8,
    len: u32,
    pos: u32,
    b1: u8,
) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_until_byte(bytes, pos as usize, b1) as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_until_any2(
    ptr: *const u8,
    len: u32,
    pos: u32,
    b1: u8,
    b2: u8,
) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_until_any2(bytes, pos as usize, b1, b2) as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_until_any3(
    ptr: *const u8,
    len: u32,
    pos: u32,
    b1: u8,
    b2: u8,
    b3: u8,
) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_until_any3(bytes, pos as usize, b1, b2, b3) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_seven_simd_primitives() {
        assert_eq!(scan_ascii_ws(b"   \t\nabc", 0), 4);
        assert_eq!(scan_ascii_ws(b"        \t\t   x", 0), 13);
        assert_eq!(scan_ascii_ws_nl(b" \t\r\n abc", 0), 5);
        assert_eq!(scan_ascii_ws_nl(b" \t\r\n \t\r\n\n!x", 0), 9);
        assert_eq!(scan_ascii_ident(b"foo_123+bar", 0), 7);
        assert_eq!(scan_ascii_ident(b"abcdefgh_123456!", 0), 15);
        assert_eq!(scan_ascii_ident("abc中def".as_bytes(), 0), 3);
        assert_eq!(scan_ascii_digits(b"123_456x", 0), 7);
        assert_eq!(scan_ascii_digits(b"1234567890_123!", 0), 14);
        assert_eq!(scan_until_byte(b"hello world\nnext", 0, b'\n'), 11);
        assert_eq!(scan_until_byte(b"hello", 10, b'\n'), 5);
        assert_eq!(scan_until_any2(b"abc\\def\"ghi", 0, b'"', b'\\'), 3);
        assert_eq!(scan_until_any3(b"abc{def\\ghi\"j", 0, b'"', b'\\', b'{'), 3);
    }

    #[test]
    fn c_abi_simd_exports_match_rust() {
        let s = b"   \t\t\t   foo_bar123\n";
        unsafe {
            assert_eq!(lignin_simd_scan_ascii_ws(s.as_ptr(), s.len() as u32, 0), 9);
            assert_eq!(
                lignin_simd_scan_ascii_ident(s.as_ptr(), s.len() as u32, 9),
                19
            );
            assert_eq!(
                lignin_simd_scan_until_byte(s.as_ptr(), s.len() as u32, 0, b'\n'),
                19
            );
        }
    }
}
