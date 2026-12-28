use std::{fmt, io};

use crate::id::CanonicalAstId;
use crate::text::TextRange;

/// Formats an I/O failure for a tool or language binding. Raw OS messages depend on the
/// machine's locale, so use the error kind and keep the numeric code for troubleshooting.
pub fn io_error(context: impl fmt::Display, error: io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => {
            let reason = match error.kind() {
                io::ErrorKind::NotFound => "file or directory not found".to_owned(),
                io::ErrorKind::AlreadyExists => "file or directory already exists".to_owned(),
                kind => kind.to_string(),
            };
            format!("{context}: {reason} (os error {code})")
        }
        None => format!("{context}: {error}"),
    }
}

/// Renders a group of diagnostics as one message per line.
pub fn format_errors(errors: &[impl fmt::Display]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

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
    pub const INTERFACE_CYCLE: Self = Self(2001);
    pub const EXTERNAL_OPAQUE: Self = Self(2002);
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

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?}[{}] at bytes {}..{}: {}",
            self.severity, self.code.0, self.range.start.0, self.range.end.0, self.message
        )
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_diagnostics_keep_os_codes_and_application_details() {
        let error = io::Error::from_raw_os_error(2);
        assert_eq!(
            io_error("source.py", error),
            "source.py: file or directory not found (os error 2)"
        );
        let error = io::Error::other("unknown project path");
        assert_eq!(io_error("plugin", error), "plugin: unknown project path");
    }
}
