//! Link base grammars, named semantics and public templates before resolving nodes and slots.
use lignin_grammar_ir::{RuleItem, SemanticForm, SurfaceGrammarIr, TemplateForm, TraitImplForm};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

type Decode = fn(&str) -> Result<SurfaceGrammarIr, String>;

#[derive(Clone)]
struct Exports {
    templates: BTreeMap<String, TemplateForm>,
    scopes: Vec<SemanticForm>,
    typings: Vec<SemanticForm>,
    trait_impls: Vec<TraitImplForm>,
}

impl Exports {
    fn contains(&self, name: &str) -> bool {
        self.templates.contains_key(name)
            || self
                .scopes
                .iter()
                .chain(&self.typings)
                .any(|g| g.name == name)
            || self.trait_impls.iter().any(|imp| imp.trait_name == name)
    }
}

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
        if let Some(base) = ir.base.take() {
            let path = resolve_path(origin, &base.path)?;
            if !self.stack.insert(path.clone()) {
                return Err(format!("cyclic grammar import '{}'", path.display()));
            }
            let src =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            self.contents
                .extend_from_slice(&Sha256::digest(src.as_bytes()));
            let parent = self
                .load(&src, Some(&path))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            self.stack.remove(&path);
            ir = extend_grammar(parent, ir, &base.omit_tokens)?;
        }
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
                    && !exports.contains(item)
                    && !(path == "std/traits"
                        && crate::validate::KNOWN_UNIVERSAL_TRAITS.contains(&item.as_str()))
                {
                    return Err(format!("module '{path}' does not export '{item}'"));
                }
            }
            let selected = |name: &String| all || import.items.contains(name);
            // A scope and typing group often share a name. Select both, and
            // retain the declared order of actions within each group.
            for (kind, dest, groups) in [
                ("scope", &mut ir.scopes, exports.scopes),
                ("typing", &mut ir.typings, exports.typings),
            ] {
                for group in groups.into_iter().filter(|g| selected(&g.name)) {
                    if dest.iter().any(|g| g.name == group.name) {
                        return Err(format!(
                            "duplicate {kind} import '{}' from '{path}'",
                            group.name
                        ));
                    }
                    dest.push(group);
                }
            }
            for imp in exports
                .trait_impls
                .into_iter()
                .filter(|i| selected(&i.trait_name))
            {
                if ir
                    .trait_impls
                    .iter()
                    .any(|i| i.trait_name == imp.trait_name && i.target_node == imp.target_node)
                {
                    return Err(format!(
                        "duplicate impl '{}' for '{}' from '{path}'",
                        imp.trait_name, imp.target_node
                    ));
                }
                ir.trait_impls.push(imp);
            }
            for (name, mut t) in exports.templates {
                if !selected(&name) {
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
        let embedded = lignin_grammar_ir::LIG_STD_MODULES
            .iter()
            .find(|(name, _)| *name == path);
        let id = if embedded.is_some() {
            PathBuf::from(path)
        } else {
            if path.starts_with("std/") {
                return Err(format!("unknown standard grammar module '{path}'"));
            }
            resolve_path(origin, path)?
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
        let mut exports = Exports {
            templates: BTreeMap::new(),
            scopes: dep.scopes,
            typings: dep.typings,
            trait_impls: dep.trait_impls,
        };
        for template in &mut dep.templates {
            for item in &mut template.body {
                qualify(item, &local, &prefix);
            }
            if template.is_pub {
                exports
                    .templates
                    .insert(template.name.clone(), template.clone());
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

fn resolve_path(origin: Option<&Path>, path: &str) -> Result<PathBuf, String> {
    let base = origin
        .and_then(Path::parent)
        .ok_or_else(|| format!("import '{path}' needs a grammar source path"))?;
    let relative = format!("{}.lig", path.trim_end_matches(".lig"));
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
        .map_err(|e| format!("{}: {e}", p.display()))
}

/// Replace rules in their original positions so the file entry and the
/// order of the inherited alternatives stay stable. New rules follow them.
fn overlay<T>(base: &mut Vec<T>, local: Vec<T>, name: impl Fn(&T) -> &str) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for item in local {
        if !seen.insert(name(&item).to_owned()) {
            return Err(format!("duplicate declaration '{}'", name(&item)));
        }
        if let Some(old) = base.iter_mut().find(|old| name(old) == name(&item)) {
            *old = item;
        } else {
            base.push(item);
        }
    }
    Ok(())
}

fn extend_grammar(
    mut base: SurfaceGrammarIr,
    dialect: SurfaceGrammarIr,
    omit_tokens: &[String],
) -> Result<SurfaceGrammarIr, String> {
    // Resolve against the final schema, with local rules ahead of inherited
    // ones at each level of precedence (context, token, default).
    base.highlights.splice(..0, dialect.highlights);
    base.name = dialect.name;
    base.imports = dialect.imports;
    base.asi = dialect.asi.or(base.asi);
    base.recovery_delimiters.extend(dialect.recovery_delimiters);
    let mut omit: BTreeSet<_> = omit_tokens.iter().collect();
    for lexer in &mut base.lexers {
        for mode in &mut lexer.modes {
            mode.tokens.retain(|t| {
                omit.remove(&t.name);
                !omit_tokens.contains(&t.name)
            });
        }
    }
    if let Some(name) = omit.first() {
        return Err(format!("unknown inherited token '{name}'"));
    }
    for mut lexer in dialect.lexers {
        if base.lexers.is_empty() {
            base.lexers.push(lexer);
            continue;
        }
        base.lexers[0].trivia.append(&mut lexer.trivia);
        base.lexers[0]
            .virtual_tokens
            .append(&mut lexer.virtual_tokens);
        for mut mode in lexer.modes {
            let Some(parent) = base
                .lexers
                .iter_mut()
                .flat_map(|l| &mut l.modes)
                .find(|m| m.name == mode.name)
            else {
                base.lexers[0].modes.push(mode);
                continue;
            };
            // Equal-length matches prefer local keywords over the inherited identifier.
            for (inherited, local) in [
                (&mut parent.tokens, &mut mode.tokens),
                (&mut parent.trivia, &mut mode.trivia),
            ] {
                inherited.retain(|old| !local.iter().any(|t| t.name == old.name));
                local.append(inherited);
                std::mem::swap(inherited, local);
            }
            if mode.extends.is_some() {
                parent.extends = mode.extends;
            }
        }
    }
    overlay(&mut base.nodes, dialect.nodes, |d| &d.name)?;
    overlay(&mut base.choices, dialect.choices, |d| &d.name)?;
    overlay(&mut base.pratts, dialect.pratts, |d| &d.name)?;
    overlay(&mut base.templates, dialect.templates, |d| &d.name)?;
    overlay(&mut base.predicates, dialect.predicates, |d| &d.name)?;
    overlay(&mut base.scopes, dialect.scopes, |d| &d.name)?;
    overlay(&mut base.typings, dialect.typings, |d| &d.name)?;
    for item in dialect.trait_impls {
        if let Some(old) = base
            .trait_impls
            .iter_mut()
            .find(|imp| imp.trait_name == item.trait_name && imp.target_node == item.target_node)
        {
            *old = item;
        } else {
            base.trait_impls.push(item);
        }
    }
    base.rewrite_entries.extend(dialect.rewrite_entries);
    Ok(base)
}
