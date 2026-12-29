//! Workspace discovery, `lignin.toml` configuration and external dependency resolution in Rust.
//! Discovery runs without subprocesses by default.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lignin_base::{FileId, LanguageId, SymbolId, UnitId};
use serde::Deserialize;

use crate::vfs::{RootKind, VfsPath, VfsSnapshot};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CanonicalUnitKey(pub Box<str>);

/// Explicit workspace settings from `lignin.toml`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct LigninConfig {
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub go: GoConfig,
    #[serde(default)]
    pub python: PythonConfig,
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GoConfig {
    pub vendor: Option<bool>,
    pub goos: Option<String>,
    pub goarch: Option<String>,
    pub cgo: Option<bool>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PythonConfig {
    pub venv: Option<String>,
    #[serde(default)]
    pub extra_paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PluginConfig {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub digest: Option<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
    pub hook: Option<String>,
}

impl LigninConfig {
    pub fn from_toml(src: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(src)
    }

    pub fn to_target_profile(&self) -> TargetProfile {
        TargetProfile {
            goos: self
                .go
                .goos
                .clone()
                .unwrap_or_else(|| normalize_goos(std::env::consts::OS).to_string())
                .into_boxed_str(),
            goarch: self
                .go
                .goarch
                .clone()
                .unwrap_or_else(|| normalize_goarch(std::env::consts::ARCH).to_string())
                .into_boxed_str(),
            cgo: self.go.cgo.unwrap_or(true),
            tags: self
                .go
                .tags
                .iter()
                .map(|t| t.clone().into_boxed_str())
                .collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TargetProfile {
    pub goos: Box<str>,
    pub goarch: Box<str>,
    pub cgo: bool,
    pub tags: Vec<Box<str>>,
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
        Self {
            goos: normalize_goos(std::env::consts::OS).into(),
            goarch: normalize_goarch(std::env::consts::ARCH).into(),
            cgo: true,
            tags: Vec::new(),
        }
    }
}

impl TargetProfile {
    pub fn layout_hash(&self) -> u64 {
        let mut h = blake3::Hasher::new();
        h.update(b"lignin.target_profile.v1\0");
        h.update(self.goos.as_bytes());
        h.update(b"\0");
        h.update(self.goarch.as_bytes());
        h.update(&[self.cgo as u8]);
        for t in &self.tags {
            h.update(b"\0");
            h.update(t.as_bytes());
        }
        u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompilationUnit {
    pub id: UnitId,
    pub language: LanguageId,
    pub root_kind: RootKind,
    pub canonical_name: CanonicalUnitKey,
    pub files: Arc<[FileId]>,
    /// Go `*_test.go` files in the same package can access private symbols without contributing
    /// to the package's public exports.
    pub test_overlay_files: Arc<[FileId]>,
    pub visibility_boundary: Option<VfsPath>,
    pub unit_layout_hash: u64,
    /// Public names declared by a Python module or package initializer.
    pub public_all: Option<Arc<[Box<str>]>>,
    /// Whether the unit is a PEP 420 namespace package.
    pub is_namespace_pkg: bool,
    pub is_package_init: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImportKind {
    Value,
    Type,
    Module,
    Grammar,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportRequest {
    pub origin_file: FileId,
    pub origin_unit: UnitId,
    pub specifier: String,
    pub specifier_sym: SymbolId,
    pub relative_level: u8,
    pub kind: ImportKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnresolvedReason {
    NotFound,
    InternalPackageDenied,
    RelativeImportBeyondTopLevel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportResolution {
    Unit(UnitId),
    StubShadowed {
        stub_unit: UnitId,
        impl_unit: Option<UnitId>,
    },
    ExternalOpaque {
        canonical_name: CanonicalUnitKey,
    },
    Unresolved(UnresolvedReason),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceLayout {
    pub units: BTreeMap<UnitId, CompilationUnit>,
    pub by_name: BTreeMap<CanonicalUnitKey, UnitId>,
    /// Python prefers adjacent `.pyi` files to third-party stubs and typeshed.
    pub stub_by_name: BTreeMap<CanonicalUnitKey, UnitId>,
    pub third_party_stubs: BTreeMap<CanonicalUnitKey, UnitId>,
    pub stdlib_stubs: BTreeMap<CanonicalUnitKey, UnitId>,
    pub target_profile: TargetProfile,
    pub project_imports: BTreeMap<(UnitId, String), CanonicalUnitKey>,
}

impl WorkspaceLayout {
    pub fn discover(vfs: &VfsSnapshot, profile: &TargetProfile) -> Self {
        let mut layout = Self {
            target_profile: profile.clone(),
            ..Self::default()
        };
        for mut part in [
            GoProjectDiscoverer.discover(vfs, profile),
            PythonProjectDiscoverer.discover(vfs, profile),
            LigProjectDiscoverer.discover(vfs, profile),
        ] {
            let base = layout.units.len() as u32;
            for (_, mut unit) in part.units {
                unit.id.0 += base;
                layout.units.insert(unit.id, unit);
            }
            for (dest, src) in [
                (&mut layout.by_name, &mut part.by_name),
                (&mut layout.stub_by_name, &mut part.stub_by_name),
                (&mut layout.third_party_stubs, &mut part.third_party_stubs),
                (&mut layout.stdlib_stubs, &mut part.stdlib_stubs),
            ] {
                dest.extend(
                    std::mem::take(src)
                        .into_iter()
                        .map(|(k, id)| (k, UnitId(id.0 + base))),
                );
            }
        }
        layout
    }

    pub fn apply_project_mapping(
        &mut self,
        vfs: &VfsSnapshot,
        languages: &BTreeMap<FileId, LanguageId>,
        mut mapping: ProjectMapping,
    ) -> Result<(), String> {
        let mut files = BTreeSet::new();
        let mut groups = BTreeMap::<CanonicalUnitKey, (LanguageId, Vec<FileId>)>::new();
        mapping.members.sort();
        for (path, name) in mapping.members {
            let file = vfs
                .file_id(&VfsPath::new(&path))
                .ok_or_else(|| format!("unknown project path {path}"))?;
            let &lang = languages
                .get(&file)
                .ok_or_else(|| format!("missing syntax for {path}"))?;
            if !files.insert(file)
                || name.trim().is_empty()
                || name.contains('\0')
                || vfs.entry(file).unwrap().root_kind != RootKind::Workspace
            {
                return Err(format!("invalid project assignment for {path}"));
            }
            let (language, group) = groups
                .entry(CanonicalUnitKey(name.into()))
                .or_insert((lang, Vec::new()));
            if *language != lang {
                return Err(format!("mixed languages in compilation unit for {path}"));
            }
            group.push(file);
        }
        let mut updated = self.clone();
        let mut next = updated.units.last_key_value().map_or(0, |(id, _)| id.0 + 1);
        let mut empty = BTreeSet::new();
        for unit in updated.units.values_mut() {
            if unit
                .files
                .iter()
                .chain(unit.test_overlay_files.iter())
                .any(|f| files.contains(f))
            {
                for members in [&mut unit.files, &mut unit.test_overlay_files] {
                    *members = members
                        .iter()
                        .copied()
                        .filter(|f| !files.contains(f))
                        .collect();
                }
                if unit.files.is_empty() && unit.test_overlay_files.is_empty() {
                    empty.insert(unit.id);
                }
            }
        }
        updated.units.retain(|id, _| !empty.contains(id));
        for index in [
            &mut updated.by_name,
            &mut updated.stub_by_name,
            &mut updated.third_party_stubs,
            &mut updated.stdlib_stubs,
        ] {
            index.retain(|_, id| !empty.contains(id));
        }
        for (name, (lang, members)) in groups {
            if updated.by_name.contains_key(&name) {
                return Err(format!("duplicate project unit {}", name.0));
            }
            let id = UnitId(next);
            next += 1;
            updated.by_name.insert(name.clone(), id);
            updated.units.insert(
                id,
                CompilationUnit {
                    id,
                    language: lang,
                    root_kind: RootKind::Workspace,
                    canonical_name: name,
                    files: members.into(),
                    test_overlay_files: Arc::from([]),
                    visibility_boundary: None,
                    unit_layout_hash: self.target_profile.layout_hash(),
                    public_all: None,
                    is_namespace_pkg: false,
                    is_package_init: false,
                },
            );
        }
        mapping.imports.sort();
        for (origin, specifier, target) in mapping.imports {
            let key = CanonicalUnitKey(origin.into());
            let &id = updated
                .by_name
                .get(&key)
                .ok_or_else(|| format!("unknown origin unit {}", key.0))?;
            let name = CanonicalUnitKey(target.into());
            if specifier.is_empty()
                || name.0.is_empty()
                || updated
                    .project_imports
                    .insert((id, specifier.clone()), name.clone())
                    .is_some()
            {
                return Err(format!("invalid import mapping for {specifier}"));
            }
            let unit = updated.units.get_mut(&id).unwrap();
            let mut h = blake3::Hasher::new();
            h.update(&unit.unit_layout_hash.to_le_bytes());
            h.update(&(specifier.len() as u64).to_le_bytes());
            h.update(specifier.as_bytes());
            h.update(name.0.as_bytes());
            unit.unit_layout_hash =
                u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap());
        }
        *self = updated;
        Ok(())
    }

    pub fn resolve_import(&self, req: &ImportRequest) -> ImportResolution {
        // Go limits visibility to the parent of the last path segment named `internal`.
        let mapped = (req.relative_level == 0 && !self.project_imports.is_empty())
            .then(|| {
                self.project_imports
                    .get(&(req.origin_unit, req.specifier.clone()))
            })
            .flatten();
        let specifier = mapped.map_or(req.specifier.as_str(), |name| name.0.as_ref());
        let segments: Vec<&str> = specifier.split('/').collect();
        if let Some(internal_idx) = segments.iter().rposition(|&s| s == "internal") {
            let allowed_prefix = segments[..internal_idx].join("/");
            if let Some(origin_unit) = self.units.get(&req.origin_unit) {
                let origin_name = origin_unit.canonical_name.0.as_ref();
                let allowed = allowed_prefix.is_empty()
                    || origin_name == allowed_prefix
                    || origin_name.starts_with(&format!("{allowed_prefix}/"));
                if !allowed {
                    return ImportResolution::Unresolved(UnresolvedReason::InternalPackageDenied);
                }
            }
        }

        // Reject Python relative imports that climb above the package root.
        let target_name = if req.relative_level > 0 {
            let Some(origin_unit) = self.units.get(&req.origin_unit) else {
                return ImportResolution::Unresolved(UnresolvedReason::NotFound);
            };
            let parts: Vec<&str> = origin_unit.canonical_name.0.split('.').collect();
            let drop = req.relative_level as usize - usize::from(origin_unit.is_package_init);
            if drop >= parts.len() {
                return ImportResolution::Unresolved(
                    UnresolvedReason::RelativeImportBeyondTopLevel,
                );
            }
            let keep = parts.len() - drop;
            let mut prefix = parts[..keep].join(".");
            if !req.specifier.is_empty() {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(&req.specifier);
            }
            CanonicalUnitKey(prefix.into_boxed_str())
        } else {
            CanonicalUnitKey(specifier.into())
        };

        // Search adjacent `.pyi`, `*-stubs`, stdlib typeshed and `.py`, in that order.
        let origin = self.units.get(&req.origin_unit).map(|u| u.language);
        let impl_unit = self.by_name.get(&target_name).copied().and_then(|id| {
            if origin.is_none() || self.units.get(&id).map(|u| u.language) == origin {
                return Some(id);
            }
            self.units
                .values()
                .find(|u| Some(u.language) == origin && u.canonical_name == target_name)
                .map(|u| u.id)
        });
        if origin.is_some_and(|lang| lang != LanguageId::PYTHON) {
            return impl_unit.map_or(
                ImportResolution::ExternalOpaque {
                    canonical_name: target_name,
                },
                ImportResolution::Unit,
            );
        }
        if let Some(&stub_unit) = self.stub_by_name.get(&target_name) {
            return ImportResolution::StubShadowed {
                stub_unit,
                impl_unit,
            };
        }
        if let Some(&stub_unit) = self.third_party_stubs.get(&target_name) {
            return ImportResolution::StubShadowed {
                stub_unit,
                impl_unit,
            };
        }
        if let Some(&stub_unit) = self.stdlib_stubs.get(&target_name) {
            return ImportResolution::StubShadowed {
                stub_unit,
                impl_unit,
            };
        }

        if let Some(uid) = impl_unit {
            ImportResolution::Unit(uid)
        } else {
            ImportResolution::ExternalOpaque {
                canonical_name: target_name,
            }
        }
    }
}

/// Project hook paths refer only to files already present in the VFS.
#[derive(Clone, Debug, Default)]
pub struct ProjectMapping {
    pub members: Vec<(String, String)>,
    pub imports: Vec<(String, String, String)>,
}

pub trait ProjectDiscovererHook: Send + Sync {
    fn discover_project(
        &self,
        root: &str,
        config: &str,
        vfs: &VfsSnapshot,
    ) -> Result<ProjectMapping, String>;
}

pub trait ProjectDiscoverer {
    fn discover(&self, vfs: &VfsSnapshot, profile: &TargetProfile) -> WorkspaceLayout;
}

// ---------------------------------------------------------------------------
// Go manifest parsing, build constraints and project discovery
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct GoModInfo {
    pub module_path: Option<String>,
    pub requires: Vec<(String, String)>,
    pub replaces: BTreeMap<String, String>,
}

pub fn parse_go_mod(src: &str) -> GoModInfo {
    let mut info = GoModInfo::default();
    let mut in_require = false;
    let mut in_replace = false;
    for raw in src.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == ")" {
            in_require = false;
            in_replace = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("module ") {
            info.module_path = Some(rest.trim().to_string());
        } else if line.starts_with("require (") {
            in_require = true;
        } else if line.starts_with("replace (") {
            in_replace = true;
        } else if let Some(rest) = line.strip_prefix("require ") {
            let mut parts = rest.split_whitespace();
            if let (Some(m), Some(v)) = (parts.next(), parts.next()) {
                info.requires.push((m.to_string(), v.to_string()));
            }
        } else if let Some(rest) = line.strip_prefix("replace ") {
            if let Some((lhs, rhs)) = rest.split_once("=>") {
                if let Some(m) = lhs.split_whitespace().next() {
                    info.replaces.insert(m.to_string(), rhs.trim().to_string());
                }
            }
        } else if in_require {
            let mut parts = line.split_whitespace();
            if let (Some(m), Some(v)) = (parts.next(), parts.next()) {
                info.requires.push((m.to_string(), v.to_string()));
            }
        } else if in_replace
            && let Some((lhs, rhs)) = line.split_once("=>")
            && let Some(m) = lhs.split_whitespace().next()
        {
            info.replaces.insert(m.to_string(), rhs.trim().to_string());
        }
    }
    info
}

pub fn parse_go_work(src: &str) -> Vec<String> {
    let mut uses = Vec::new();
    let mut in_use = false;
    for raw in src.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == ")" {
            in_use = false;
            continue;
        }
        if line.starts_with("use (") {
            in_use = true;
        } else if let Some(rest) = line.strip_prefix("use ") {
            uses.push(rest.trim().trim_matches('"').to_string());
        } else if in_use {
            uses.push(line.trim_matches('"').to_string());
        }
    }
    uses
}

pub fn parse_go_vendor_modules(src: &str) -> Vec<String> {
    let mut pkgs = Vec::new();
    for raw in src.lines() {
        let line = raw.trim();
        if !line.is_empty() && !line.starts_with('#') {
            pkgs.push(line.to_string());
        }
    }
    pkgs
}

fn go_package_name(src: &str) -> Option<&str> {
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("//") || line.starts_with("/*") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("package ") {
            return rest.split_whitespace().next();
        }
        break;
    }
    None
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

    let fname = path.rsplit('/').next().unwrap_or(path);
    let Some(stem) = fname.strip_suffix(".go") else {
        return true;
    };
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

/// Resolve a go.work use path lexically. Virtual projects need not exist on disk.
fn go_work_member(dir: &str, member: &str) -> String {
    use std::path::{Component, Path, PathBuf};
    let mut resolved = PathBuf::new();
    for part in Path::new(dir).join(member).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if resolved.file_name().is_some() => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    VfsPath::new(resolved.to_string_lossy()).as_str().to_owned()
}

pub struct GoProjectDiscoverer;
impl ProjectDiscoverer for GoProjectDiscoverer {
    fn discover(&self, vfs: &VfsSnapshot, profile: &TargetProfile) -> WorkspaceLayout {
        let mut layout = WorkspaceLayout {
            target_profile: profile.clone(),
            ..Default::default()
        };

        // A package inherits only its nearest module and the workspaces that
        // explicitly include it. Dependencies propagate through the import graph.
        let profile_hash = profile.layout_hash();
        let mut modules = BTreeMap::new();
        let mut workspaces = BTreeMap::<String, BTreeSet<[u8; 32]>>::new();
        for (_, entry) in vfs.files() {
            let path = entry.path.as_str();
            let (dir, filename) = path.rsplit_once('/').unwrap_or(("", path));
            let Some(text) = entry.text.as_deref() else {
                continue;
            };
            match filename {
                "go.mod" => {
                    let info = parse_go_mod(text);
                    if let Some(module) = info.module_path {
                        let mut hash = blake3::Hasher::new();
                        hash.update(b"lignin.go.module\0");
                        hash.update(&profile_hash.to_le_bytes());
                        hash.update(module.as_bytes());
                        for (name, version) in info.requires {
                            hash.update(b"\0require\0")
                                .update(name.as_bytes())
                                .update(b"\0")
                                .update(version.as_bytes());
                        }
                        for (name, target) in info.replaces {
                            hash.update(b"\0replace\0")
                                .update(name.as_bytes())
                                .update(b"\0")
                                .update(target.as_bytes());
                        }
                        modules.insert(dir, (module, hash));
                    }
                }
                "go.work" => {
                    let hash = *blake3::hash(text.as_bytes()).as_bytes();
                    for member in parse_go_work(text) {
                        workspaces
                            .entry(go_work_member(dir, &member))
                            .or_default()
                            .insert(hash);
                    }
                }
                _ => {}
            }
        }
        let modules = modules
            .into_iter()
            .map(|(dir, (module, mut hash))| {
                if let Some(work) = workspaces.get(dir) {
                    for digest in work {
                        hash.update(b"\0work\0").update(digest);
                    }
                }
                let fingerprint =
                    u64::from_le_bytes(hash.finalize().as_bytes()[..8].try_into().unwrap());
                (dir, (module, fingerprint))
            })
            .collect::<BTreeMap<_, _>>();

        #[derive(Default)]
        struct PkgBucket {
            regular: Vec<FileId>,
            test_overlay: Vec<FileId>,
            blackbox_test: Vec<FileId>,
        }
        let mut by_pkg_dir: BTreeMap<String, (u64, PkgBucket)> = BTreeMap::new();

        for (&fid, entry) in vfs.files() {
            let p = entry.path.as_str();
            if !p.ends_with(".go") {
                continue;
            }
            if !matches_go_filename_constraints(p, profile) {
                continue;
            }
            let src = entry.text.as_deref().unwrap_or("");
            if !parse_go_build_directives(src, profile) {
                continue;
            }
            let dir = p.rsplit_once('/').map_or("", |(d, _)| d);
            let is_test_file = p.ends_with("_test.go");
            let pkg_name = go_package_name(src).unwrap_or("");
            let mut prefix = dir;
            let (canonical, hash) = loop {
                if let Some((module, hash)) = modules.get(prefix) {
                    let suffix = dir[prefix.len()..].trim_start_matches('/');
                    let name = if let Some(vendored) = suffix.strip_prefix("vendor/") {
                        vendored.to_owned()
                    } else if suffix.is_empty() {
                        module.clone()
                    } else {
                        format!("{module}/{suffix}")
                    };
                    break (name, *hash);
                }
                if prefix.is_empty() {
                    break (
                        dir.strip_prefix("vendor/").unwrap_or(dir).to_owned(),
                        profile_hash,
                    );
                }
                prefix = prefix.rsplit_once('/').map_or("", |(p, _)| p);
            };
            let (_, bucket) = by_pkg_dir
                .entry(canonical)
                .or_insert_with(|| (hash, PkgBucket::default()));
            if is_test_file && pkg_name.ends_with("_test") {
                bucket.blackbox_test.push(fid);
            } else if is_test_file {
                bucket.test_overlay.push(fid);
            } else {
                bucket.regular.push(fid);
            }
        }

        let mut next_uid = 0u32;
        for (dir, (unit_layout_hash, mut bucket)) in by_pkg_dir {
            bucket.regular.sort();
            bucket.test_overlay.sort();
            bucket.blackbox_test.sort();
            if !bucket.regular.is_empty() || !bucket.test_overlay.is_empty() {
                let uid = UnitId(next_uid);
                next_uid += 1;
                let key = CanonicalUnitKey(dir.clone().into_boxed_str());
                layout.by_name.insert(key.clone(), uid);
                layout.units.insert(
                    uid,
                    CompilationUnit {
                        id: uid,
                        language: LanguageId::GO,
                        root_kind: bucket
                            .regular
                            .first()
                            .or_else(|| bucket.test_overlay.first())
                            .and_then(|&id| vfs.entry(id))
                            .map_or(RootKind::Workspace, |e| e.root_kind),
                        canonical_name: key,
                        files: bucket.regular.into(),
                        test_overlay_files: bucket.test_overlay.into(),
                        visibility_boundary: None,
                        unit_layout_hash,
                        public_all: None,
                        is_namespace_pkg: false,
                        is_package_init: false,
                    },
                );
            }
            if !bucket.blackbox_test.is_empty() {
                let uid = UnitId(next_uid);
                next_uid += 1;
                let key = CanonicalUnitKey(format!("{dir}_test").into_boxed_str());
                layout.by_name.insert(key.clone(), uid);
                layout.units.insert(
                    uid,
                    CompilationUnit {
                        id: uid,
                        language: LanguageId::GO,
                        root_kind: RootKind::Workspace,
                        canonical_name: key,
                        files: bucket.blackbox_test.into(),
                        test_overlay_files: Arc::from([]),
                        visibility_boundary: None,
                        unit_layout_hash,
                        public_all: None,
                        is_namespace_pkg: false,
                        is_package_init: false,
                    },
                );
            }
        }
        layout
    }
}

// ---------------------------------------------------------------------------
// Python project metadata, `.pth` files, namespace packages (PEP 420) and stub lookup (PEP 561)
// ---------------------------------------------------------------------------

pub fn parse_pth_file(src: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("import ") {
            continue;
        }
        paths.push(line.to_string());
    }
    paths
}

mod exports;
pub(crate) use exports::{ExportList, extract_python_all};

pub struct PythonProjectDiscoverer;
impl ProjectDiscoverer for PythonProjectDiscoverer {
    fn discover(&self, vfs: &VfsSnapshot, profile: &TargetProfile) -> WorkspaceLayout {
        let mut layout = WorkspaceLayout {
            target_profile: profile.clone(),
            ..Default::default()
        };

        // Detect `src/` layouts from `pyproject.toml` and `setup.cfg` and locate package
        // initializers.
        let mut has_src_layout = vfs
            .files()
            .any(|(_, e)| e.path.as_str().starts_with("src/"));
        let mut init_dirs: BTreeSet<String> = BTreeSet::new();
        for (_, entry) in vfs.files() {
            let p = entry.path.as_str();
            if p.ends_with("pyproject.toml")
                && let Some(text) = &entry.text
            {
                if let Ok(doc) = toml::from_str::<toml::Value>(text) {
                    if let Some(tool) = doc.get("tool")
                        && ["poetry", "uv", "hatch"]
                            .iter()
                            .any(|t| tool.get(t).is_some_and(|v| v.to_string().contains("src")))
                    {
                        has_src_layout = true;
                    }
                    let find_where = doc
                        .get("tool")
                        .and_then(|t| t.get("setuptools"))
                        .and_then(|s| s.get("packages"))
                        .and_then(|p| p.get("find"))
                        .and_then(|f| f.get("where"));
                    if let Some(w) = find_where
                        && w.to_string().contains("src")
                    {
                        has_src_layout = true;
                    }
                    if let Some(pd) = doc
                        .get("tool")
                        .and_then(|t| t.get("setuptools"))
                        .and_then(|s| s.get("package-dir"))
                        && pd.to_string().contains("src")
                    {
                        has_src_layout = true;
                    }
                } else if text.contains("src") {
                    has_src_layout = true;
                }
            } else if p.ends_with("setup.cfg")
                && let Some(text) = &entry.text
                && text.contains("= src")
            {
                has_src_layout = true;
            }
            if p.ends_with("/__init__.py") || p.ends_with("/__init__.pyi") {
                if let Some((d, _)) = p.rsplit_once('/') {
                    init_dirs.insert(d.to_string());
                }
            }
        }

        let mut namespace_candidates = BTreeMap::new();
        let mut next_uid = 0u32;
        for (&fid, entry) in vfs.files() {
            let p = entry.path.as_str();
            let is_pyi = p.ends_with(".pyi");
            let is_py = p.ends_with(".py");
            if !is_py && !is_pyi {
                continue;
            }
            let stripped = if has_src_layout && !entry.root_kind.is_external() {
                p.strip_prefix("src/").unwrap_or(p)
            } else {
                p
            };
            let is_stubs_pkg = stripped.contains("-stubs/");
            let stem = stripped
                .replace("-stubs/", "/")
                .trim_end_matches(".pyi")
                .trim_end_matches(".py")
                .replace('/', ".");
            let mod_name = stem.trim_end_matches(".__init__");
            for (end, _) in mod_name.match_indices('.') {
                namespace_candidates
                    .entry(CanonicalUnitKey(mod_name[..end].into()))
                    .or_insert(entry.root_kind);
            }
            let key = CanonicalUnitKey(mod_name.into());
            let dir = p.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            let is_ns = !dir.is_empty() && !init_dirs.contains(dir);
            let public_all = entry
                .analysis_text()
                .and_then(|src| extract_python_all(src));

            let uid = UnitId(next_uid);
            next_uid += 1;
            if is_pyi {
                if entry.root_kind == RootKind::Stdlib {
                    layout.stdlib_stubs.insert(key.clone(), uid);
                } else if is_stubs_pkg {
                    layout.third_party_stubs.insert(key.clone(), uid);
                } else {
                    layout.stub_by_name.insert(key.clone(), uid);
                }
            } else {
                layout.by_name.insert(key.clone(), uid);
            }
            layout.units.insert(
                uid,
                CompilationUnit {
                    id: uid,
                    language: LanguageId::PYTHON,
                    root_kind: entry.root_kind,
                    canonical_name: key,
                    files: Arc::from([fid]),
                    test_overlay_files: Arc::from([]),
                    visibility_boundary: None,
                    unit_layout_hash: profile.layout_hash(),
                    public_all,
                    is_namespace_pkg: is_ns,
                    is_package_init: p.ends_with("/__init__.py") || p.ends_with("/__init__.pyi"),
                },
            );
        }
        for (name, root_kind) in namespace_candidates {
            if layout.by_name.contains_key(&name)
                || layout.stub_by_name.contains_key(&name)
                || layout.third_party_stubs.contains_key(&name)
                || layout.stdlib_stubs.contains_key(&name)
            {
                continue;
            }
            let id = UnitId(next_uid);
            next_uid += 1;
            layout.by_name.insert(name.clone(), id);
            layout.units.insert(
                id,
                CompilationUnit {
                    id,
                    language: LanguageId::PYTHON,
                    root_kind,
                    canonical_name: name,
                    files: Arc::from([]),
                    test_overlay_files: Arc::from([]),
                    visibility_boundary: None,
                    unit_layout_hash: profile.layout_hash(),
                    public_all: None,
                    is_namespace_pkg: true,
                    is_package_init: false,
                },
            );
        }
        layout
    }
}

pub struct LigProjectDiscoverer;
impl ProjectDiscoverer for LigProjectDiscoverer {
    fn discover(&self, vfs: &VfsSnapshot, _profile: &TargetProfile) -> WorkspaceLayout {
        let mut layout = WorkspaceLayout::default();
        let mut next_uid = 0u32;

        for &(std_mod, _) in lignin_base::LIG_STD_MODULES {
            let uid = UnitId(next_uid);
            next_uid += 1;
            let key = CanonicalUnitKey(std_mod.into());
            layout.by_name.insert(key.clone(), uid);
            layout.units.insert(
                uid,
                CompilationUnit {
                    id: uid,
                    language: LanguageId::LIG,
                    root_kind: RootKind::Stdlib,
                    canonical_name: key,
                    files: vfs
                        .file_id(&VfsPath::new(format!("@lignin/{std_mod}.lig")))
                        .into_iter()
                        .collect(),
                    test_overlay_files: Arc::from([]),
                    visibility_boundary: None,
                    unit_layout_hash: 0,
                    public_all: None,
                    is_namespace_pkg: false,
                    is_package_init: false,
                },
            );
        }

        for (&fid, entry) in vfs.files() {
            if !entry.path.as_str().ends_with(".lig") || entry.root_kind == RootKind::Stdlib {
                continue;
            }
            let uid = UnitId(next_uid);
            next_uid += 1;
            let path = entry.path.as_str();
            let key = CanonicalUnitKey(
                path.strip_prefix("grammars/")
                    .unwrap_or(path)
                    .trim_end_matches(".lig")
                    .into(),
            );
            layout.by_name.insert(key.clone(), uid);
            layout.units.insert(
                uid,
                CompilationUnit {
                    id: uid,
                    language: LanguageId::LIG,
                    root_kind: entry.root_kind,
                    canonical_name: key,
                    files: Arc::from([fid]),
                    test_overlay_files: Arc::from([]),
                    visibility_boundary: None,
                    unit_layout_hash: 0,
                    public_all: None,
                    is_namespace_pkg: false,
                    is_package_init: false,
                },
            );
        }
        layout
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::Vfs;

    #[test]
    fn go_layout_hash_follows_owning_module_and_workspace_membership() {
        let mut vfs = Vfs::new();
        for (path, text) in [
            (
                "a/go.mod",
                "module example.com/a\nrequire example.com/dep v1.0.0\n",
            ),
            ("a/lib/lib.go", "package lib"),
            ("a/lib/lib_test.go", "package lib_test"),
            ("a/nested/go.mod", "module example.com/nested\n"),
            ("a/nested/n.go", "package nested"),
            ("b/go.mod", "module example.com/b\n"),
            ("b/main.go", "package main"),
            ("tools/go.work", "use ../a\n"),
        ] {
            vfs.set_file_str(VfsPath::new(path), RootKind::Workspace, text);
        }
        let hashes = |vfs: &Vfs| {
            let layout = WorkspaceLayout::discover(&vfs.snapshot(), &TargetProfile::default());
            [
                "example.com/a/lib",
                "example.com/a/lib_test",
                "example.com/nested",
                "example.com/b",
            ]
            .map(|name| {
                let id = layout.by_name[&CanonicalUnitKey(name.into())];
                layout.units[&id].unit_layout_hash
            })
        };
        let before = hashes(&vfs);
        vfs.set_file_str(
            VfsPath::new("a/go.mod"),
            RootKind::Workspace,
            "module example.com/a\nrequire example.com/dep v1.1.0\n",
        );
        let after = hashes(&vfs);
        assert_ne!(before[0], after[0]);
        assert_eq!(after[0], after[1]);
        assert_eq!(before[2..], after[2..]);
        vfs.set_file_str(
            VfsPath::new("tools/go.work"),
            RootKind::Workspace,
            "use ../a\nreplace example.com/dep => ../other\n",
        );
        let work = hashes(&vfs);
        assert_ne!(work[0], after[0]);
        assert_eq!(work[2..], after[2..]);
    }

    #[test]
    fn go_internal_segment_guard_and_build_constraints() {
        let mut vfs = Vfs::new();
        let f_app = vfs.set_file_str(
            VfsPath::new("acme/app/main.go"),
            RootKind::Workspace,
            "package app",
        );
        let f_helper = vfs.set_file_str(
            VfsPath::new("acme/other/internal_helpers/h.go"),
            RootKind::Workspace,
            "package internal_helpers",
        );
        vfs.set_file_str(
            VfsPath::new("acme/other/internal/secret/s.go"),
            RootKind::Workspace,
            "package secret",
        );
        vfs.set_file_str(
            VfsPath::new("acme/app/foo_test.go"),
            RootKind::Workspace,
            "package app_test",
        );
        let snap = vfs.snapshot();
        let profile = TargetProfile {
            goos: "linux".into(),
            goarch: "amd64".into(),
            cgo: true,
            tags: vec!["integration".into()],
        };
        let layout = GoProjectDiscoverer.discover(&snap, &profile);
        let app_uid = layout.by_name[&CanonicalUnitKey("acme/app".into())];
        assert!(
            layout
                .by_name
                .contains_key(&CanonicalUnitKey("acme/app_test".into()))
        );

        // Denied: cross-tree internal/
        let denied = layout.resolve_import(&ImportRequest {
            origin_file: f_app,
            origin_unit: app_uid,
            specifier: "acme/other/internal/secret".into(),
            specifier_sym: SymbolId(0),
            relative_level: 0,
            kind: ImportKind::Module,
        });
        assert_eq!(
            denied,
            ImportResolution::Unresolved(UnresolvedReason::InternalPackageDenied)
        );

        // Allowed: `internal_helpers` is NOT an `internal` path segment
        let allowed = layout.resolve_import(&ImportRequest {
            origin_file: f_app,
            origin_unit: app_uid,
            specifier: "acme/other/internal_helpers".into(),
            specifier_sym: SymbolId(1),
            relative_level: 0,
            kind: ImportKind::Module,
        });
        assert!(matches!(allowed, ImportResolution::Unit(_)));
        let _ = f_helper;

        // Recursive-descent //go:build with parens
        assert!(eval_go_build_constraint(
            "(linux || darwin) && !(arm64 || windows)",
            &profile
        ));
        assert!(!eval_go_build_constraint(
            "(linux && arm64) || windows",
            &profile
        ));
        assert!(parse_go_build_directives(
            "//go:build linux && amd64\npackage p\n",
            &profile
        ));
        assert!(!parse_go_build_directives(
            "// +build windows\npackage p\n",
            &profile
        ));
        assert!(matches_go_filename_constraints(
            "net_linux_amd64.go",
            &profile
        ));
        assert!(!matches_go_filename_constraints("net_windows.go", &profile));
    }

    #[test]
    fn python_pep561_four_tier_and_lignin_toml() {
        let mut vfs = Vfs::new();
        let f_py = vfs.set_file_str(VfsPath::new("pkg/mod_a.py"), RootKind::Workspace, "");
        vfs.set_file_str(VfsPath::new("pkg/mod_a.pyi"), RootKind::Workspace, "");
        vfs.set_file_str(VfsPath::new("os.pyi"), RootKind::Stdlib, "");
        vfs.set_file_str(
            VfsPath::new("pkg/__init__.py"),
            RootKind::Workspace,
            "__all__ = [\"mod_a\"]\n",
        );
        let snap = vfs.snapshot();
        let layout = PythonProjectDiscoverer.discover(&snap, &TargetProfile::default());
        let impl_uid = layout.by_name[&CanonicalUnitKey("pkg.mod_a".into())];
        let stub_uid = layout.stub_by_name[&CanonicalUnitKey("pkg.mod_a".into())];

        let res = layout.resolve_import(&ImportRequest {
            origin_file: f_py,
            origin_unit: impl_uid,
            specifier: "pkg.mod_a".into(),
            specifier_sym: SymbolId(0),
            relative_level: 0,
            kind: ImportKind::Module,
        });
        assert_eq!(
            res,
            ImportResolution::StubShadowed {
                stub_unit: stub_uid,
                impl_unit: Some(impl_uid),
            }
        );

        let os_res = layout.resolve_import(&ImportRequest {
            origin_file: f_py,
            origin_unit: impl_uid,
            specifier: "os".into(),
            specifier_sym: SymbolId(1),
            relative_level: 0,
            kind: ImportKind::Module,
        });
        assert!(matches!(
            os_res,
            ImportResolution::StubShadowed {
                impl_unit: None,
                ..
            }
        ));

        let pkg_unit = &layout.units[&layout.by_name[&CanonicalUnitKey("pkg".into())]];
        assert_eq!(pkg_unit.public_all.as_deref(), Some(&["mod_a".into()][..]));

        let cfg = LigninConfig::from_toml(
            r#"
roots = ["src"]
[go]
goos = "linux"
tags = ["fast"]
[[plugins]]
name = "myhook"
kind = "tier_b"
path = "plugins/myhook.wasm"
"#,
        )
        .unwrap();
        assert_eq!(cfg.roots, vec!["src"]);
        assert_eq!(cfg.go.tags, vec!["fast"]);
        assert_eq!(cfg.plugins[0].name, "myhook");
    }
}
