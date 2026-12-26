//! 单步惰性声明式 filter 运行时原语（规格 02 §2.2–2.3）

/// CPython 双列宽缩进帧（tabstop=8 与 tabstop=1）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct IndentFrame {
    pub col_8: u32,
    pub col_1: u32,
}

impl IndentFrame {
    #[inline]
    pub const fn pack(self) -> u64 {
        ((self.col_8 as u64) << 32) | (self.col_1 as u64)
    }

    #[inline]
    pub const fn unpack(raw: u64) -> Self {
        Self {
            col_8: (raw >> 32) as u32,
            col_1: raw as u32,
        }
    }
}

/// Stage 2 附着在非 Trivia Token 上的只读布局信号
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct TriviaFlags {
    pub has_preceding_newline: bool,
    pub has_line_indent: bool,
    pub indent_start: u32,
    pub indent_len: u32,
}

/// CPython 双列宽缩进计算（兼容合法混排并检出 TabError）
#[inline]
pub fn visual_cols_dual(slice: &str, tab_width: u32) -> IndentFrame {
    let tw = if tab_width == 0 { 8 } else { tab_width };
    let mut col_8 = 0u32;
    let mut col_1 = 0u32;
    for b in slice.bytes() {
        if b == b'\t' {
            col_8 = (col_8 / tw + 1) * tw;
            col_1 += 1;
        } else {
            col_8 += 1;
            col_1 += 1;
        }
    }
    IndentFrame { col_8, col_1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_column_width_calculation() {
        assert_eq!(visual_cols_dual("    ", 8), IndentFrame { col_8: 4, col_1: 4 });
        assert_eq!(visual_cols_dual("\t", 8), IndentFrame { col_8: 8, col_1: 1 });
        assert_eq!(visual_cols_dual("  \t", 8), IndentFrame { col_8: 8, col_1: 3 });
        let f = IndentFrame { col_8: 12, col_1: 5 };
        assert_eq!(IndentFrame::unpack(f.pack()), f);
    }
}
