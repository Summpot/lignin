//! 7 条批量 SIMD 扫描原语（规格 03 §5.2）
//! 三目标共享完全一致的单调推进与停机语义；原生端提供 SWAR 快路径与 C ABI 导出供 Cranelift JIT 链接。

/// 1. 连续跳过水平空白 `[ \t]`（不越过 `\r` / `\n`）
#[inline(always)]
pub fn scan_ascii_ws(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos + 8 <= len {
        let word = u64::from_ne_bytes(bytes[pos..pos + 8].try_into().unwrap());
        // Check if every byte is either ' ' (0x20) or '\t' (0x09)
        let eq_sp = word ^ 0x2020_2020_2020_2020;
        let eq_tb = word ^ 0x0909_0909_0909_0909;
        let zero_sp = eq_sp.wrapping_sub(0x0101_0101_0101_0101) & !eq_sp & 0x8080_8080_8080_8080;
        let zero_tb = eq_tb.wrapping_sub(0x0101_0101_0101_0101) & !eq_tb & 0x8080_8080_8080_8080;
        let ok = zero_sp | zero_tb;
        if ok == 0x8080_8080_8080_8080 {
            pos += 8;
        } else {
            break;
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

/// 2. 连续跳过空白与换行 `[ \t\r\n]`
#[inline(always)]
pub fn scan_ascii_ws_nl(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos + 8 <= len {
        let word = u64::from_ne_bytes(bytes[pos..pos + 8].try_into().unwrap());
        // Fast reject: all whitespace bytes are <= 0x20
        if (word & 0xC0C0_C0C0_C0C0_C0C0) != 0 {
            break;
        }
        let mut all = true;
        for &b in &bytes[pos..pos + 8] {
            if !matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                all = false;
                break;
            }
        }
        if all {
            pos += 8;
        } else {
            break;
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

/// 3. 连续跳过 ASCII 标识符字符 `[a-zA-Z0-9_]`（遇 >= 0x80 停止并回落 UCD-Trie DFA）
#[inline(always)]
pub fn scan_ascii_ident(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos + 8 <= len {
        let word = u64::from_ne_bytes(bytes[pos..pos + 8].try_into().unwrap());
        // Fast stop on any non-ASCII byte (>= 0x80)
        if (word & 0x8080_8080_8080_8080) != 0 {
            break;
        }
        let mut all = true;
        for &b in &bytes[pos..pos + 8] {
            if !(b.is_ascii_alphanumeric() || b == b'_') {
                all = false;
                break;
            }
        }
        if all {
            pos += 8;
        } else {
            break;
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

/// 4. 连续跳过 ASCII 数字与下划线 `[0-9_]`
#[inline(always)]
pub fn scan_ascii_digits(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos + 8 <= len {
        let mut all = true;
        for &b in &bytes[pos..pos + 8] {
            if !(b.is_ascii_digit() || b == b'_') {
                all = false;
                break;
            }
        }
        if all {
            pos += 8;
        } else {
            break;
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

/// 5. 扫描直至命中 `b1` 或 EOF（返回命中的下标或 `bytes.len()`）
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

/// 6. 扫描直至命中 `b1` 或 `b2` 或 EOF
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

/// 7. 扫描直至命中 `b1`、`b2` 或 `b3` 或 EOF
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
// C ABI exports for Cranelift JIT linkage (Spec 03 §5.2)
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
