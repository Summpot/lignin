//! 7 条批量 SIMD 扫描原语（规格 03 §5.2）
//! 三目标共享完全一致的单调推进与停机语义。

/// 1. 连续跳过水平空白 `[ \t]`（不越过 `\r` / `\n`）
#[inline]
pub fn scan_ascii_ws(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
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
#[inline]
pub fn scan_ascii_ws_nl(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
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
#[inline]
pub fn scan_ascii_ident(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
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
#[inline]
pub fn scan_ascii_digits(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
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
#[inline]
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
#[inline]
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
#[inline]
pub fn scan_until_any3(bytes: &[u8], pos: usize, b1: u8, b2: u8, b3: u8) -> usize {
    if pos >= bytes.len() {
        return bytes.len();
    }
    match memchr::memchr3(b1, b2, b3, &bytes[pos..]) {
        Some(rel) => pos + rel,
        None => bytes.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_seven_simd_primitives() {
        assert_eq!(scan_ascii_ws(b"   \t\nabc", 0), 4);
        assert_eq!(scan_ascii_ws_nl(b" \t\r\n abc", 0), 5);
        assert_eq!(scan_ascii_ident(b"foo_123+bar", 0), 7);
        assert_eq!(scan_ascii_ident("abc中def".as_bytes(), 0), 3);
        assert_eq!(scan_ascii_digits(b"123_456x", 0), 7);
        assert_eq!(scan_until_byte(b"hello world\nnext", 0, b'\n'), 11);
        assert_eq!(scan_until_byte(b"hello", 10, b'\n'), 5);
        assert_eq!(scan_until_any2(b"abc\\def\"ghi", 0, b'"', b'\\'), 3);
        assert_eq!(scan_until_any3(b"abc{def\\ghi\"j", 0, b'"', b'\\', b'{'), 3);
    }
}
