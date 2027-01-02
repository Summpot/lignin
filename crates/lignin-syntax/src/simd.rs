//! Lexer scans shared by all three backends. The seven LIR primitives
//! also expose a C ABI for the Cranelift JIT.

mod class;
pub(crate) use class::scan_class;

/// Skips horizontal whitespace `[ \t]`.
#[inline(always)]
pub fn scan_ascii_ws(bytes: &[u8], pos: usize) -> usize {
    scan_class(bytes, pos, &class::WS, false)
}

/// Skips spaces, tabs and line breaks.
#[inline(always)]
pub fn scan_ascii_ws_nl(bytes: &[u8], pos: usize) -> usize {
    scan_class(bytes, pos, &class::WS_NL, false)
}

/// Skips ASCII identifier bytes. The DFA handles non-ASCII input.
#[inline(always)]
pub fn scan_ascii_ident(bytes: &[u8], pos: usize) -> usize {
    scan_class(bytes, pos, &class::IDENT, false)
}

/// Skips ASCII digits and underscores.
#[inline(always)]
pub fn scan_ascii_digits(bytes: &[u8], pos: usize) -> usize {
    scan_class(bytes, pos, &class::DIGITS, false)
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

/// Scan after an opening delimiter, skipping runs that cannot start a marker.
pub fn scan_delimited(
    bytes: &[u8],
    mut pos: usize,
    open: &[u8],
    close: &[u8],
    nested: bool,
) -> Option<usize> {
    let first = *close.first()?;
    let mut depth = 1usize;
    while pos < bytes.len() {
        pos = if nested {
            scan_until_any2(bytes, pos, *open.first()?, first)
        } else {
            scan_until_byte(bytes, pos, first)
        };
        if pos == bytes.len() {
            return None;
        } else if nested && bytes[pos..].starts_with(open) {
            depth += 1;
            pos += open.len();
        } else if bytes[pos..].starts_with(close) {
            pos += close.len();
            depth -= 1;
            if depth == 0 {
                return Some(pos);
            }
        } else {
            pos += 1;
        }
    }
    None
}

/// One literal or counted scanner, shared by emitted Rust and the table interpreters.
pub struct Delimiter<'a> {
    pub open: &'a [u8],
    pub close: &'a [u8],
    pub nested: bool,
    pub count: u8,
    pub minimum: usize,
}

impl Delimiter<'_> {
    pub fn scan(&self, bytes: &[u8], pos: usize, read: &mut usize) -> Option<usize> {
        if self.open.first().is_some_and(|b| Some(b) != bytes.get(pos)) {
            return None;
        }
        let start = pos + self.open.len();
        *read = (*read).max(start.min(bytes.len()));
        if !bytes[pos..].starts_with(self.open) {
            return None;
        }
        let (end, through) = if self.count == 0 {
            let end = scan_delimited(bytes, start, self.open, self.close, self.nested);
            (end, end.unwrap_or(bytes.len()))
        } else {
            scan_counted(bytes, start, self.count, self.minimum, self.close[0])
        };
        *read = (*read).max(through);
        end
    }
}

/// Count a repeated byte before the opening quote and require the same
/// suffix on the closing quote. Also report the furthest offset examined.
pub fn scan_counted(
    bytes: &[u8],
    start: usize,
    count: u8,
    minimum: usize,
    quote: u8,
) -> (Option<usize>, usize) {
    let mut pos = start;
    while bytes.get(pos) == Some(&count) {
        pos += 1;
    }
    if pos - start < minimum || bytes.get(pos) != Some(&quote) {
        return (None, pos);
    }
    let suffix = &bytes[start..pos];
    loop {
        pos = scan_until_byte(bytes, pos + 1, quote);
        if pos == bytes.len() {
            return (None, pos);
        }
        if bytes[pos + 1..].starts_with(suffix) {
            let end = pos + 1 + suffix.len();
            return (Some(end), end);
        }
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

/// # Safety
/// A non-null `ptr` must reference `len` readable bytes in one allocation
/// that stay immutable for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_ascii_ws(ptr: *const u8, len: u32, pos: u32) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_ascii_ws(bytes, pos as usize) as u32
}

/// # Safety
/// A non-null `ptr` must reference `len` readable bytes in one allocation
/// that stay immutable for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_ascii_ws_nl(ptr: *const u8, len: u32, pos: u32) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_ascii_ws_nl(bytes, pos as usize) as u32
}

/// # Safety
/// A non-null `ptr` must reference `len` readable bytes in one allocation
/// that stay immutable for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_ascii_ident(ptr: *const u8, len: u32, pos: u32) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_ascii_ident(bytes, pos as usize) as u32
}

/// # Safety
/// A non-null `ptr` must reference `len` readable bytes in one allocation
/// that stay immutable for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lignin_simd_scan_ascii_digits(ptr: *const u8, len: u32, pos: u32) -> u32 {
    let bytes = unsafe { slice_from_raw(ptr, len) };
    scan_ascii_digits(bytes, pos as usize) as u32
}

/// # Safety
/// A non-null `ptr` must reference `len` readable bytes in one allocation
/// that stay immutable for the duration of the call.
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

/// # Safety
/// A non-null `ptr` must reference `len` readable bytes in one allocation
/// that stay immutable for the duration of the call.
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

/// # Safety
/// A non-null `ptr` must reference `len` readable bytes in one allocation
/// that stay immutable for the duration of the call.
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
    fn delimiters_handle_nesting_false_closers_and_eof() {
        let body = format!("{}/* 子 */ end */", "text / and * ".repeat(128));
        let s = format!("/*{body}tail");
        assert_eq!(
            scan_delimited(s.as_bytes(), 2, b"/*", b"*/", true),
            Some(2 + body.len())
        );
        assert_eq!(
            scan_delimited(&s.as_bytes()[..body.len()], 2, b"/*", b"*/", true),
            None
        );
        assert_eq!(
            scan_delimited(b"<a<<b>>c>>", 1, b"<<", b">>", false),
            Some(7)
        );
        assert_eq!(scan_delimited(b"/*/", 2, b"/*", b"*/", true), None);

        let raw = br###"r##"first"# second"##"###;
        assert_eq!(
            scan_counted(raw, 1, b'#', 0, b'"'),
            (Some(raw.len()), raw.len())
        );
        assert_eq!(
            scan_counted(&raw[..raw.len() - 1], 1, b'#', 0, b'"'),
            (None, raw.len() - 1)
        );
        assert_eq!(scan_counted(b"r\"x\"", 1, b'#', 1, b'"'), (None, 1));
        assert_eq!(scan_counted(b"r\"x\"", 1, b'#', 0, b'"'), (Some(4), 4));
    }

    #[test]
    fn ascii_primitives_stop_on_exact_class_boundaries() {
        for b in 0..=255u8 {
            for pos in [0, 4, 5, 15, 16, 31, 32, 63, 64, 127] {
                let expected = |matches| if matches { 160 } else { pos };
                let mut data = [b' '; 160];
                data[pos] = b;
                assert_eq!(scan_ascii_ws(&data, 0), expected(matches!(b, b' ' | b'\t')));
                assert_eq!(
                    scan_ascii_ws_nl(&data, 0),
                    expected(matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                );
                data.fill(b'0');
                data[pos] = b;
                assert_eq!(
                    scan_ascii_digits(&data, 0),
                    expected(b.is_ascii_digit() || b == b'_')
                );
                assert_eq!(
                    scan_ascii_ident(&data, 0),
                    expected(b.is_ascii_alphanumeric() || b == b'_')
                );
            }
        }
    }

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
