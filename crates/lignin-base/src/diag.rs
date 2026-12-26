use crate::id::CanonicalAstId;
use crate::text::TextRange;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct DiagnosticCode(pub u32);

impl DiagnosticCode {
    pub const LEX_ERROR: Self = Self(1001);
    pub const PARSE_ERROR: Self = Self(1002);
    pub const UNEXPECTED_EOF: Self = Self(1003);
    pub const MISSING_REQUIRED: Self = Self(1004);
    pub const INVALID_LHS: Self = Self(1005);
    pub const TRAP_DEPTH_EXCEEDED: Self = Self(1901);
    pub const TRAP_STACK_OVERFLOW: Self = Self(1902);
    pub const TRAP_FUEL_EXHAUSTED: Self = Self(1903);
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Diagnostic {
    pub code: DiagnosticCode,
    pub severity: Severity,
    pub message: Box<str>,
    pub range: TextRange,
    pub canonical_id: Option<CanonicalAstId>,
}

impl Diagnostic {
    pub fn error(code: DiagnosticCode, message: impl Into<Box<str>>, range: TextRange) -> Self {
        Self {
            code,
            severity: Severity::Error,
            message: message.into(),
            range,
            canonical_id: None,
        }
    }

    pub fn warning(code: DiagnosticCode, message: impl Into<Box<str>>, range: TextRange) -> Self {
        Self {
            code,
            severity: Severity::Warning,
            message: message.into(),
            range,
            canonical_id: None,
        }
    }
}
