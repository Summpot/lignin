use lignin_base::TextRange;
use thiserror::Error;

/// 只读 S 表达式视图抽象（供 Stage 0 RawSExpr 与 Stage 1/2 CstSExprAdapter 共享同一套解码器）
pub trait SExprView: Sized {
    fn span(&self) -> TextRange;
    fn as_list(&self) -> Option<&[Self]>;
    fn as_symbol(&self) -> Option<&str>;
    fn as_keyword(&self) -> Option<&str>;
    fn as_string(&self) -> Option<&str>;
    /// `#rx"..."` 或 `#rx#*"..."#*`，返回原始正则体（不含外层定界符）
    fn as_regex(&self) -> Option<&str>;
    fn as_int(&self) -> Option<i64>;
    fn as_bool(&self) -> Option<bool>;
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("decode error at {}..{}: {message}", span.start.0, span.end.0)]
pub struct DecodeError {
    pub span: TextRange,
    pub message: String,
}

impl DecodeError {
    pub fn new(span: TextRange, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }
}
