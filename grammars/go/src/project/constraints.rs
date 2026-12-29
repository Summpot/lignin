//! Target selection and build constraints.
use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GoConfig {
    pub vendor: Option<bool>,
    pub goos: Option<String>,
    pub goarch: Option<String>,
    pub cgo: Option<bool>,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl GoConfig {
    pub fn profile(&self) -> TargetProfile {
        TargetProfile {
            goos: self
                .goos
                .clone()
                .unwrap_or_else(|| normalize_goos(std::env::consts::OS).to_owned())
                .into(),
            goarch: self
                .goarch
                .clone()
                .unwrap_or_else(|| normalize_goarch(std::env::consts::ARCH).to_owned())
                .into(),
            cgo: self.cgo.unwrap_or(true),
            tags: self.tags.iter().map(|t| t.clone().into()).collect(),
            vendor: self.vendor.unwrap_or(true),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TargetProfile {
    pub goos: Box<str>,
    pub goarch: Box<str>,
    pub cgo: bool,
    pub tags: Vec<Box<str>>,
    pub vendor: bool,
}

fn normalize_goos(rust_os: &str) -> &'static str {
    match rust_os {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        "freebsd" => "freebsd",
        "openbsd" => "openbsd",
        "netbsd" => "netbsd",
        "android" => "android",
        "ios" => "ios",
        _ => "linux",
    }
}

fn normalize_goarch(rust_arch: &str) -> &'static str {
    match rust_arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "arm" => "arm",
        "riscv64" => "riscv64",
        "wasm32" | "wasm64" => "wasm",
        _ => "amd64",
    }
}

impl Default for TargetProfile {
    fn default() -> Self {
        GoConfig::default().profile()
    }
}

impl TargetProfile {
    pub fn layout_hash(&self) -> u64 {
        let mut h = blake3::Hasher::new();
        h.update(b"lignin.go.profile.v1\0");
        h.update(self.goos.as_bytes());
        h.update(b"\0");
        h.update(self.goarch.as_bytes());
        h.update(&[self.cgo as u8, self.vendor as u8]);
        for t in &self.tags {
            h.update(b"\0");
            h.update(t.as_bytes());
        }
        u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap())
    }
}

fn is_unix_goos(goos: &str) -> bool {
    matches!(
        goos,
        "aix"
            | "android"
            | "darwin"
            | "dragonfly"
            | "freebsd"
            | "hurd"
            | "illumos"
            | "ios"
            | "linux"
            | "netbsd"
            | "openbsd"
            | "solaris"
    )
}

fn match_go_tag(tag: &str, profile: &TargetProfile) -> bool {
    tag == profile.goos.as_ref()
        || tag == profile.goarch.as_ref()
        || (tag == "unix" && is_unix_goos(profile.goos.as_ref()))
        || (tag == "cgo" && profile.cgo)
        || profile.tags.iter().any(|t| t.as_ref() == tag)
}

/// Evaluates `//go:build` expressions by recursive descent with `||`, `&&`, `!` and parentheses.
pub fn eval_go_build_constraint(expr: &str, profile: &TargetProfile) -> bool {
    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
        profile: &'a TargetProfile,
    }
    impl<'a> Parser<'a> {
        fn skip_ws(&mut self) {
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
        }
        fn parse_or(&mut self) -> bool {
            let mut left = self.parse_and();
            loop {
                self.skip_ws();
                if self.bytes[self.pos..].starts_with(b"||") {
                    self.pos += 2;
                    let right = self.parse_and();
                    left = left || right;
                } else {
                    break;
                }
            }
            left
        }
        fn parse_and(&mut self) -> bool {
            let mut left = self.parse_unary();
            loop {
                self.skip_ws();
                if self.bytes[self.pos..].starts_with(b"&&") {
                    self.pos += 2;
                    let right = self.parse_unary();
                    left = left && right;
                } else {
                    break;
                }
            }
            left
        }
        fn parse_unary(&mut self) -> bool {
            self.skip_ws();
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b'!' {
                self.pos += 1;
                return !self.parse_unary();
            }
            self.parse_primary()
        }
        fn parse_primary(&mut self) -> bool {
            self.skip_ws();
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b'(' {
                self.pos += 1;
                let v = self.parse_or();
                self.skip_ws();
                if self.pos < self.bytes.len() && self.bytes[self.pos] == b')' {
                    self.pos += 1;
                }
                return v;
            }
            let start = self.pos;
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            let tag = std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("");
            if tag.is_empty() {
                true
            } else {
                match_go_tag(tag, self.profile)
            }
        }
    }

    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut p = Parser {
        bytes: trimmed.as_bytes(),
        pos: 0,
        profile,
    };
    p.parse_or()
}

/// Evaluates Go file headers, giving `//go:build` precedence over `// +build` directives.
pub fn parse_go_build_directives(source: &str, profile: &TargetProfile) -> bool {
    let mut plus_build_lines = Vec::new();
    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("package ") {
            break;
        }
        if let Some(expr) = line.strip_prefix("//go:build ") {
            return eval_go_build_constraint(expr, profile);
        }
        if let Some(expr) = line.strip_prefix("// +build ") {
            plus_build_lines.push(expr);
        }
    }
    // In `// +build`, combine lines with AND, space-separated terms with OR and comma-separated
    // tags with AND.
    for expr in plus_build_lines {
        let line_ok = expr.split_whitespace().any(|term| {
            term.split(',').all(|atom| {
                if let Some(neg) = atom.strip_prefix('!') {
                    !match_go_tag(neg, profile)
                } else {
                    match_go_tag(atom, profile)
                }
            })
        });
        if !line_ok {
            return false;
        }
    }
    true
}

pub(super) fn file_stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// Checks Go platform suffixes such as `_linux.go`, `_amd64.go` and `_linux_amd64_test.go`.
pub fn matches_go_filename_constraints(path: &str, profile: &TargetProfile) -> bool {
    const KNOWN_OS: &[&str] = &[
        "aix",
        "android",
        "darwin",
        "dragonfly",
        "freebsd",
        "hurd",
        "illumos",
        "ios",
        "js",
        "linux",
        "netbsd",
        "openbsd",
        "plan9",
        "solaris",
        "wasip1",
        "windows",
    ];
    const KNOWN_ARCH: &[&str] = &[
        "386", "amd64", "arm", "arm64", "loong64", "mips", "mips64", "mips64le", "mipsle", "ppc64",
        "ppc64le", "riscv64", "s390x", "wasm",
    ];

    let stem = file_stem(path);
    let stem = stem.strip_suffix("_test").unwrap_or(stem);
    let parts: Vec<&str> = stem.split('_').collect();
    if parts.len() <= 1 {
        return true;
    }

    let last = *parts.last().unwrap();
    if last == "unix" && parts.len() >= 2 {
        return is_unix_goos(profile.goos.as_ref());
    }
    if KNOWN_ARCH.contains(&last) {
        if last != profile.goarch.as_ref() {
            return false;
        }
        if parts.len() >= 3 {
            let prev = parts[parts.len() - 2];
            if KNOWN_OS.contains(&prev) && prev != profile.goos.as_ref() {
                return false;
            }
        }
    } else if KNOWN_OS.contains(&last) && last != profile.goos.as_ref() {
        return false;
    }
    true
}
