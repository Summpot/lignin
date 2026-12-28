//! Link template imports without exporting private helpers into the caller's namespace.
use lignin_grammar_ir::{RuleItem, SurfaceGrammarIr, TemplateForm};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

type Decode = fn(&str) -> Result<SurfaceGrammarIr, String>;
type Exports = BTreeMap<String, TemplateForm>;

/// The hash input includes transitive sources in declaration order, independent of checkout path.
pub fn link_grammar(
    source: &str,
    origin: Option<&Path>,
    decode: Decode,
) -> Result<(Vec<u8>, SurfaceGrammarIr), String> {
    let mut linker = Linker {
        decode,
        contents: source.as_bytes().to_vec(),
        modules: BTreeMap::new(),
        stack: BTreeSet::new(),
        helpers: Vec::new(),
    };
    if let Some(p) = origin {
        linker.stack.insert(
            p.canonicalize()
                .map_err(|e| format!("{}: {e}", p.display()))?,
        );
    }
    let mut ir = linker.load(source, origin)?;
    ir.templates.extend(linker.helpers);
    Ok((linker.contents, ir))
}

struct Linker {
    decode: Decode,
    contents: Vec<u8>,
    modules: BTreeMap<PathBuf, Exports>,
    stack: BTreeSet<PathBuf>,
    helpers: Vec<TemplateForm>,
}
impl Linker {
    fn load(&mut self, source: &str, origin: Option<&Path>) -> Result<SurfaceGrammarIr, String> {
        let mut ir = (self.decode)(source)?;
        let mut names = BTreeSet::new();
        for t in &ir.templates {
            if !names.insert(t.name.clone()) {
                return Err(format!("duplicate template '{}'", t.name));
            }
        }
        for import in std::mem::take(&mut ir.imports) {
            let path = import.path.trim_end_matches(".lig");
            let exports = self.module(origin, path)?;
            let all = import.items.is_empty() || import.items.iter().any(|s| s == "*");
            for item in &import.items {
                if item != "*"
                    && !exports.contains_key(item)
                    && !(path == "std/traits"
                        && crate::validate::KNOWN_UNIVERSAL_TRAITS.contains(&item.as_str()))
                {
                    return Err(format!("module '{path}' does not export '{item}'"));
                }
            }
            for (name, mut t) in exports {
                if !all && !import.items.contains(&name) {
                    continue;
                }
                if !names.insert(name.clone()) {
                    return Err(format!("duplicate import '{name}' from '{path}'"));
                }
                t.is_pub = false;
                ir.templates.push(t);
            }
        }
        Ok(ir)
    }
    fn module(&mut self, origin: Option<&Path>, path: &str) -> Result<Exports, String> {
        let embedded = lignin_base::LIG_STD_MODULES
            .iter()
            .find(|(name, _)| *name == path);
        let id = if embedded.is_some() {
            PathBuf::from(path)
        } else {
            if path.starts_with("std/") {
                return Err(format!("unknown standard grammar module '{path}'"));
            }
            let base = origin
                .and_then(Path::parent)
                .ok_or_else(|| format!("import '{path}' needs a grammar source path"))?;
            let relative = format!("{path}.lig");
            let p = std::iter::once(base.join(&relative))
                .chain(base.ancestors().map(|d| d.join("grammars").join(&relative)))
                .find(|p| p.is_file())
                .ok_or_else(|| {
                    format!(
                        "cannot find grammar import '{path}' from {}",
                        base.display()
                    )
                })?;
            p.canonicalize()
                .map_err(|e| format!("{}: {e}", p.display()))?
        };
        if let Some(exports) = self.modules.get(&id) {
            return Ok(exports.clone());
        }
        if !self.stack.insert(id.clone()) {
            return Err(format!("cyclic grammar import '{}'", id.display()));
        }
        let src = match embedded {
            Some((_, s)) => s.to_string(),
            None => std::fs::read_to_string(&id).map_err(|e| format!("{}: {e}", id.display()))?,
        };
        self.contents
            .extend_from_slice(&Sha256::digest(src.as_bytes()));
        let mut dep = self
            .load(&src, Some(&id))
            .map_err(|e| format!("{}: {e}", id.display()))?;
        self.stack.remove(&id);
        let prefix = format!("\0{}.", self.modules.len());
        let local = dep
            .templates
            .iter()
            .map(|t| t.name.as_str().to_owned())
            .collect();
        let mut exports = Exports::new();
        for template in &mut dep.templates {
            for item in &mut template.body {
                qualify(item, &local, &prefix);
            }
            if template.is_pub {
                exports.insert(template.name.clone(), template.clone());
            }
            template.name.insert_str(0, &prefix);
            template.is_pub = false;
        }
        self.helpers.extend(dep.templates);
        self.modules.insert(id, exports.clone());
        Ok(exports)
    }
}

fn qualify(item: &mut RuleItem, local: &BTreeSet<String>, prefix: &str) {
    use RuleItem::*;
    match item {
        Call { name, args, .. } => {
            if local.contains(name) {
                name.insert_str(0, prefix);
            }
            for arg in args {
                qualify(arg, local, prefix);
            }
        }
        Field { rule: r, .. }
        | Optional(r)
        | RepeatZero(r)
        | RepeatOne(r)
        | Guard { item: r, .. } => qualify(r, local, prefix),
        Seq(v) | Alt(v) | WithLexMode { items: v, .. } | WhenCt { items: v, .. } => {
            for sub in v {
                qualify(sub, local, prefix);
            }
        }
        _ => {}
    }
}
