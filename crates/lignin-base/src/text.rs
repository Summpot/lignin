use std::ops::{Add, Sub};

/// A byte offset in a source file smaller than 4 GiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct TextSize(pub u32);

impl TextSize {
    #[inline]
    pub const fn new(val: u32) -> Self {
        Self(val)
    }

    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn to_usize(self) -> usize {
        self.0 as usize
    }

    #[inline]
    pub const fn checked_add(self, rhs: TextSize) -> Option<TextSize> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(TextSize(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn checked_sub(self, rhs: TextSize) -> Option<TextSize> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(TextSize(v)),
            None => None,
        }
    }
}

impl Add for TextSize {
    type Output = TextSize;
    #[inline]
    fn add(self, rhs: TextSize) -> Self::Output {
        TextSize(self.0 + rhs.0)
    }
}

impl Sub for TextSize {
    type Output = TextSize;
    #[inline]
    fn sub(self, rhs: TextSize) -> Self::Output {
        TextSize(self.0 - rhs.0)
    }
}

impl From<u32> for TextSize {
    #[inline]
    fn from(value: u32) -> Self {
        TextSize(value)
    }
}

/// A half-open byte range `[start, end)` in a source file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct TextRange {
    pub start: TextSize,
    pub end: TextSize,
}

impl TextRange {
    #[inline]
    pub const fn new(start: TextSize, end: TextSize) -> Self {
        assert!(start.0 <= end.0, "TextRange start must be <= end");
        Self { start, end }
    }

    #[inline]
    pub const fn empty(offset: TextSize) -> Self {
        Self {
            start: offset,
            end: offset,
        }
    }

    #[inline]
    pub const fn start(self) -> TextSize {
        self.start
    }

    #[inline]
    pub const fn end(self) -> TextSize {
        self.end
    }

    #[inline]
    pub const fn len(self) -> TextSize {
        TextSize(self.end.0 - self.start.0)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start.0 == self.end.0
    }

    #[inline]
    pub const fn contains(self, offset: TextSize) -> bool {
        self.start.0 <= offset.0 && offset.0 < self.end.0
    }

    #[inline]
    pub const fn contains_inclusive(self, offset: TextSize) -> bool {
        self.start.0 <= offset.0 && offset.0 <= self.end.0
    }

    #[inline]
    pub fn slice_str(self, text: &str) -> &str {
        &text[self.start.to_usize()..self.end.to_usize()]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct LineCol {
    /// Zero-based line number.
    pub line: u32,
    /// Zero-based column in UTF-8 bytes, UTF-16 code units or Unicode scalar values, depending on
    /// the conversion method.
    pub col: u32,
}

/// Precomputed line starts for converting between byte offsets and line and column coordinates.
/// Line lookup takes logarithmic time in the number of lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineIndex {
    line_starts: Box<[TextSize]>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = vec![TextSize(0)];
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\n' {
                starts.push(TextSize((i + 1) as u32));
            }
            i += 1;
        }
        Self {
            line_starts: starts.into_boxed_slice(),
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    pub fn line_start(&self, line: u32) -> Option<TextSize> {
        self.line_starts.get(line as usize).copied()
    }

    pub fn line_of(&self, offset: TextSize) -> u32 {
        match self.line_starts.binary_search(&offset) {
            Ok(idx) => idx as u32,
            Err(idx) => idx.saturating_sub(1) as u32,
        }
    }

    pub fn line_col_utf8(&self, offset: TextSize) -> LineCol {
        let line = self.line_of(offset);
        let start = self.line_starts[line as usize];
        LineCol {
            line,
            col: offset.0.saturating_sub(start.0),
        }
    }

    pub fn line_col_utf16(&self, text: &str, offset: TextSize) -> LineCol {
        let line = self.line_of(offset);
        let start = self.line_starts[line as usize].to_usize();
        let end = offset.to_usize().min(text.len()).max(start);
        let col = text[start..end].encode_utf16().count() as u32;
        LineCol { line, col }
    }

    pub fn line_col_scalar(&self, text: &str, offset: TextSize) -> LineCol {
        let line = self.line_of(offset);
        let start = self.line_starts[line as usize].to_usize();
        let end = offset.to_usize().min(text.len()).max(start);
        let col = text[start..end].chars().count() as u32;
        LineCol { line, col }
    }

    pub fn offset_from_utf8(&self, line_col: LineCol) -> Option<TextSize> {
        let start = self.line_start(line_col.line)?;
        Some(TextSize(start.0.checked_add(line_col.col)?))
    }

    pub fn offset_from_utf16(&self, text: &str, line_col: LineCol) -> Option<TextSize> {
        let start = self.line_start(line_col.line)?.to_usize();
        let mut units = 0u32;
        let mut byte_off = start;
        for ch in text[start..].chars() {
            if units == line_col.col {
                return Some(TextSize(byte_off as u32));
            }
            if ch == '\n' {
                return None;
            }
            units += ch.len_utf16() as u32;
            if units > line_col.col {
                return None;
            }
            byte_off += ch.len_utf8();
        }
        if units == line_col.col {
            Some(TextSize(byte_off as u32))
        } else {
            None
        }
    }

    pub fn offset_from_scalar(&self, text: &str, line_col: LineCol) -> Option<TextSize> {
        let start = self.line_start(line_col.line)?.to_usize();
        let mut count = 0u32;
        let mut byte_off = start;
        for ch in text[start..].chars() {
            if count == line_col.col {
                return Some(TextSize(byte_off as u32));
            }
            if ch == '\n' {
                return None;
            }
            count += 1;
            byte_off += ch.len_utf8();
        }
        if count == line_col.col {
            Some(TextSize(byte_off as u32))
        } else {
            None
        }
    }
}

/// Disjoint character classes used by the lexer outside its ASCII table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnicodeClass {
    XidStart,
    XidContinue,
    Other,
}

/// Product of the three XID classes with Other, Lu, Ll, other letters and Nd.
/// The first three indices are the default transitions for XID-only lexers.
pub fn unicode_partition(ch: char) -> usize {
    let runs = crate::categories::CATEGORY_RUNS;
    let i = runs.partition_point(|entry| entry >> 3 <= ch as u32);
    (runs[i - 1] as usize & 7) * 3 + UnicodeClass::of(ch) as usize
}

impl UnicodeClass {
    pub fn of(ch: char) -> Self {
        if unicode_ident::is_xid_start(ch) {
            Self::XidStart
        } else if unicode_ident::is_xid_continue(ch) {
            Self::XidContinue
        } else {
            Self::Other
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_index_multibyte_and_emoji() {
        // Before 'b', the three scalars occupy 8 UTF-8 bytes and 4 UTF-16 code units.
        let text = "a中😀b\nhello";
        let idx = LineIndex::new(text);
        let b_off = TextSize(1 + 3 + 4);
        assert_eq!(idx.line_col_utf8(b_off), LineCol { line: 0, col: 8 });
        assert_eq!(idx.line_col_utf16(text, b_off), LineCol { line: 0, col: 4 });
        assert_eq!(
            idx.line_col_scalar(text, b_off),
            LineCol { line: 0, col: 3 }
        );
        assert_eq!(
            idx.offset_from_utf16(text, LineCol { line: 0, col: 4 }),
            Some(b_off)
        );
        assert_eq!(
            idx.offset_from_scalar(text, LineCol { line: 0, col: 3 }),
            Some(b_off)
        );
        let h_off = TextSize(10);
        assert_eq!(idx.line_col_utf8(h_off), LineCol { line: 1, col: 0 });
        assert_eq!(
            idx.offset_from_utf8(LineCol { line: 1, col: 2 }),
            Some(TextSize(12))
        );
    }
}
