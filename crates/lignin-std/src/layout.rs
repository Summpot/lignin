//! 作用域布局度量原语与 `LayoutFacts`（规格 02 §2.2–2.3 & 03 §4）
//! 替代旧式 `filter`（`PythonIndentFilter` / `GoAutoSemiFilter` / `IndentFrame` / `TriviaFlags`）。

use lignin_base::TextRange;
use lignin_syntax::LayoutFrame;

/// 无状态局部 Trivia 跳过计算出的布局信号（随 `ScannedToken` 返回）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct LayoutFacts {
    pub has_preceding_newline: bool,
    pub line_indent_range: TextRange,
    pub is_joint_with_prev: bool,
}

/// 布局度量策略（`(@layout-block :metric ...)`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LayoutMetric {
    CpythonDualTab8,
    Col1,
    ByteCol,
}

/// 布局对齐规则（`(@layout-block :rule ...)`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LayoutRule {
    StrictGreater,
    AlignFirstToken,
}

/// 错位退缩进处理策略（`(@layout-block :on-misalign ...)`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MisalignPolicy {
    ConvergeTop,
    ErrorOnly,
}

/// CPython 双列宽缩进计算（`tabstop=8` 与 `tabstop=1`，兼容合法混排并检出 `TabError`）
#[inline]
pub fn visual_cols_dual(slice: &str, tab_width: u32) -> LayoutFrame {
    let tw = if tab_width == 0 { 8 } else { tab_width };
    let mut col_primary = 0u32;
    let mut col_secondary = 0u32;
    for b in slice.bytes() {
        if b == b'\t' {
            col_primary = (col_primary / tw + 1) * tw;
            col_secondary += 1;
        } else {
            col_primary += 1;
            col_secondary += 1;
        }
    }
    LayoutFrame {
        col_primary,
        col_secondary,
    }
}

/// 按度量策略计算行首空白的 `LayoutFrame`
#[inline]
pub fn measure_layout_col(slice: &str, metric: LayoutMetric) -> LayoutFrame {
    match metric {
        LayoutMetric::CpythonDualTab8 => visual_cols_dual(slice, 8),
        LayoutMetric::Col1 => {
            let c = slice.chars().count() as u32;
            LayoutFrame {
                col_primary: c,
                col_secondary: c,
            }
        }
        LayoutMetric::ByteCol => {
            let c = slice.len() as u32;
            LayoutFrame {
                col_primary: c,
                col_secondary: c,
            }
        }
    }
}

/// `LayoutEnter` 判定与压栈辅助（返回 `Some(frame)` 表示允许进入并已校验 TabError）
#[inline]
pub fn check_layout_enter(
    metric: LayoutMetric,
    rule: LayoutRule,
    parent: LayoutFrame,
    indent_slice: &str,
) -> (Option<LayoutFrame>, Option<&'static str>) {
    let frame = measure_layout_col(indent_slice, metric);
    check_layout_enter_frame(metric, rule, parent, frame)
}

/// 支持按真实首 Token 列宽（含同物理行前缀如 `let x = 1`）执行 `AlignFirstToken` 判定
#[inline]
pub fn check_layout_enter_col(
    metric: LayoutMetric,
    rule: LayoutRule,
    parent: LayoutFrame,
    indent_slice: &str,
    first_token_line_prefix: Option<&str>,
) -> (Option<LayoutFrame>, Option<&'static str>) {
    let slice = match (rule, first_token_line_prefix) {
        (LayoutRule::AlignFirstToken, Some(prefix)) => prefix,
        _ => indent_slice,
    };
    let frame = measure_layout_col(slice, metric);
    check_layout_enter_frame(metric, rule, parent, frame)
}

#[inline]
fn check_layout_enter_frame(
    metric: LayoutMetric,
    rule: LayoutRule,
    parent: LayoutFrame,
    frame: LayoutFrame,
) -> (Option<LayoutFrame>, Option<&'static str>) {
    match rule {
        LayoutRule::StrictGreater => {
            if frame.col_primary > parent.col_primary {
                let err = if matches!(metric, LayoutMetric::CpythonDualTab8)
                    && frame.col_secondary <= parent.col_secondary
                {
                    Some("inconsistent use of tabs and spaces in indentation")
                } else {
                    None
                };
                (Some(frame), err)
            } else {
                (None, Some("expected an indented block"))
            }
        }
        LayoutRule::AlignFirstToken => {
            if frame.col_primary >= parent.col_primary {
                (Some(frame), None)
            } else {
                (None, Some("expected aligned layout block"))
            }
        }
    }
}

/// `LayoutCheck` 动作
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutCheckOutcome {
    /// 继续留在当前块内
    Continue,
    /// 命中退缩进或 `:close-on` / 切片末尾，应退出当前块并执行 `LayoutExit`
    Close,
    /// 错位退缩进：栈顶已原地收敛至 `new_top`（仅 `MisalignPolicy::ConvergeTop`），不发射 DEDENT
    ConvergeTop(LayoutFrame),
}

/// 判定当前行首 Token 相对于 `layout_stack` 的下一步动作
#[inline]
pub fn check_layout_next(
    metric: LayoutMetric,
    policy: MisalignPolicy,
    stack: &[LayoutFrame],
    indent_slice: &str,
) -> (LayoutCheckOutcome, Option<&'static str>) {
    let top = stack.last().copied().unwrap_or_default();
    let prev = if stack.len() >= 2 {
        stack[stack.len() - 2]
    } else {
        LayoutFrame::default()
    };
    let cols = measure_layout_col(indent_slice, metric);
    if cols.col_primary > top.col_primary {
        let err = if matches!(metric, LayoutMetric::CpythonDualTab8)
            && cols.col_secondary <= top.col_secondary
        {
            Some("inconsistent use of tabs and spaces in indentation")
        } else {
            None
        };
        (LayoutCheckOutcome::Continue, err)
    } else if cols.col_primary == top.col_primary {
        let err = if matches!(metric, LayoutMetric::CpythonDualTab8)
            && cols.col_secondary != top.col_secondary
        {
            Some("inconsistent use of tabs and spaces in indentation")
        } else {
            None
        };
        (LayoutCheckOutcome::Continue, err)
    } else if cols.col_primary <= prev.col_primary {
        let err = if matches!(metric, LayoutMetric::CpythonDualTab8)
            && cols.col_primary == prev.col_primary
            && cols.col_secondary != prev.col_secondary
        {
            Some("inconsistent use of tabs and spaces in indentation")
        } else {
            None
        };
        (LayoutCheckOutcome::Close, err)
    } else {
        // 错位退缩进（prev.col_primary < cols.col_primary < top.col_primary）
        let err = Some("unindent does not match any outer indentation level");
        match policy {
            MisalignPolicy::ConvergeTop => (LayoutCheckOutcome::ConvergeTop(cols), err),
            MisalignPolicy::ErrorOnly => (LayoutCheckOutcome::Continue, err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_column_width_and_layout_checks() {
        assert_eq!(
            visual_cols_dual("    ", 8),
            LayoutFrame { col_primary: 4, col_secondary: 4 }
        );
        assert_eq!(
            visual_cols_dual("\t", 8),
            LayoutFrame { col_primary: 8, col_secondary: 1 }
        );
        assert_eq!(
            visual_cols_dual("  \t", 8),
            LayoutFrame { col_primary: 8, col_secondary: 3 }
        );
        let f = LayoutFrame { col_primary: 12, col_secondary: 5 };
        assert_eq!(LayoutFrame::unpack(f.pack()), f);

        let (entered, err) = check_layout_enter(
            LayoutMetric::CpythonDualTab8,
            LayoutRule::StrictGreater,
            LayoutFrame::default(),
            "    ",
        );
        assert_eq!(entered, Some(LayoutFrame { col_primary: 4, col_secondary: 4 }));
        assert!(err.is_none());

        let stack = [
            LayoutFrame { col_primary: 0, col_secondary: 0 },
            LayoutFrame { col_primary: 4, col_secondary: 4 },
        ];
        let (act, err) = check_layout_next(
            LayoutMetric::CpythonDualTab8,
            MisalignPolicy::ConvergeTop,
            &stack,
            "  ",
        );
        assert_eq!(act, LayoutCheckOutcome::ConvergeTop(LayoutFrame { col_primary: 2, col_secondary: 2 }));
        assert_eq!(err, Some("unindent does not match any outer indentation level"));

        let (act2, err2) = check_layout_next(
            LayoutMetric::CpythonDualTab8,
            MisalignPolicy::ConvergeTop,
            &stack,
            "",
        );
        assert_eq!(act2, LayoutCheckOutcome::Close);
        assert!(err2.is_none());
    }
}
