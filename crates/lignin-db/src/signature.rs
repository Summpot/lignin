//! Syntax-only signature extraction. The snapshot resolves names against
//! its own module layout, so these rows are independent of session interners.
use crate::LanguageBundle;
use lignin_base::{LanguageId, NodeId};
use lignin_syntax::{DecodedSlot, GreenArena, LocalAstIdMap};
use rkyv::{Archive, Deserialize, Serialize};

#[derive(Archive, Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Signature {
    pub local: u32,
    pub name: String,
    pub owner: String,
    pub is_type: bool,
    pub is_property: bool,
    pub is_static: bool,
    pub static_fields: Vec<u32>,
    pub bases: Vec<String>,
    pub import: Option<SignatureImport>,
    pub type_params: Vec<(String, u32)>,
    pub fields: Vec<(String, String, u32)>,
    pub parameters: Vec<(String, String, u32)>,
    pub result: String,
    pub body: Option<u64>,
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SignatureImport {
    pub module: String,
    pub relative_level: u8,
    pub item: Option<String>,
}

pub struct Tree<'a> {
    pub arena: &'a GreenArena,
    pub ids: &'a LocalAstIdMap,
    pub lang: &'a LanguageBundle,
}

impl<'a> Tree<'a> {
    pub fn kind(&self, n: NodeId) -> &str {
        self.lang
            .facts
            .as_ref()
            .and_then(|f| f.node_schema(self.arena.nodes[n.0 as usize].kind))
            .map_or("", |s| s.0)
    }
    pub fn field(&self, n: NodeId, field: &str) -> Option<DecodedSlot> {
        let (_, fields) = self
            .lang
            .facts
            .as_ref()?
            .node_schema(self.arena.nodes[n.0 as usize].kind)?;
        let idx = fields.iter().find(|f| f.0 == field)?.1;
        Some(self.arena.node_slots(n).get(idx)?.decode())
    }
    pub fn child(&self, n: NodeId, field: &str) -> Option<NodeId> {
        match self.field(n, field)? {
            DecodedSlot::LocalNode(k) => Some(NodeId(k)),
            _ => None,
        }
    }
    pub fn children(&self, n: NodeId) -> impl DoubleEndedIterator<Item = NodeId> + '_ {
        self.arena
            .node_slots(n)
            .iter()
            .filter_map(|s| match s.decode() {
                DecodedSlot::LocalNode(id) => Some(NodeId(id)),
                _ => None,
            })
    }
    fn matching(&self, n: NodeId, kind: &str) -> Vec<NodeId> {
        let mut nodes = Vec::new();
        let mut work = vec![n];
        while let Some(node) = work.pop() {
            if self.kind(node) == kind {
                nodes.push(node);
                continue;
            }
            work.extend(self.children(node).rev());
        }
        nodes
    }
    fn token(&self, t: u32) -> &str {
        self.arena
            .token_str(t, |k| self.lang.syntax.static_token_text(k))
    }
    pub fn tokens(&self, n: NodeId) -> Vec<&str> {
        let mut out = Vec::new();
        let mut todo = vec![DecodedSlot::LocalNode(n.0)];
        while let Some(s) = todo.pop() {
            match s {
                DecodedSlot::LocalNode(k) => todo.extend(
                    self.arena
                        .node_slots(NodeId(k))
                        .iter()
                        .rev()
                        .map(|s| s.decode()),
                ),
                DecodedSlot::LocalToken(t) => {
                    let text = self.token(t);
                    if !text.is_empty() {
                        out.push(text);
                    }
                }
                _ => {}
            }
        }
        out
    }
    pub fn text(&self, n: NodeId, field: &str) -> String {
        match self.field(n, field) {
            Some(DecodedSlot::LocalToken(t)) => self.token(t).to_owned(),
            Some(DecodedSlot::LocalNode(k)) => self.tokens(NodeId(k)).concat(),
            _ => String::new(),
        }
    }

    fn parameters(&self, n: NodeId, python: bool) -> Vec<(String, String, u32)> {
        let mut params = Vec::new();
        let mut first = 0;
        for item in self.matching(n, "ParamItem") {
            let Some(name) = self.children(item).find(|&c| self.kind(c) == "ParamName") else {
                continue;
            };
            let Some(local) = self.ids.local_of(name) else {
                continue;
            };
            let id = self.text(name, "name");
            let tokens = self.tokens(item);
            let Some(at) = tokens.iter().position(|&s| s == id) else {
                continue;
            };
            let tail = &tokens[at + 1..];
            let ty = if python {
                tail.strip_prefix(&[":"]).map_or(String::new(), |v| {
                    v.split(|s| matches!(*s, "=" | ","))
                        .next()
                        .unwrap_or_default()
                        .concat()
                })
            } else {
                tail.concat()
            };
            params.push((id, String::new(), local.0));
            if python || !ty.is_empty() {
                for row in &mut params[first..] {
                    row.1 = ty.clone();
                }
                first = params.len();
            }
        }
        params
    }

    fn generics(&self, n: NodeId) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        let Some(local) = self.ids.local_of(n) else {
            return out;
        };
        let tokens = self.tokens(n);
        let mut depth = 0usize;
        let mut next = false;
        for s in tokens {
            match s {
                "[" => {
                    depth += 1;
                    next = depth == 1;
                }
                "]" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                "," if depth == 1 => next = true,
                "*" | "**" => {}
                _ if next && depth == 1 => {
                    if s.starts_with(|c: char| c == '_' || c.is_alphabetic()) {
                        out.push((s.to_owned(), local.0));
                    }
                    next = false;
                }
                _ => {}
            }
        }
        out
    }

    pub fn signatures(&self, root: NodeId) -> Vec<Signature> {
        let python = self.lang.language_id == LanguageId::PYTHON;
        if !python && self.lang.language_id != LanguageId::GO {
            return Vec::new();
        }
        let mut rows = Vec::new();
        let mut properties = std::collections::BTreeSet::new();
        let mut static_methods = std::collections::BTreeSet::new();
        let mut todo = vec![(root, String::new())];
        while let Some((n, mut owner)) = todo.pop() {
            let Some(local) = self.ids.local_of(n) else {
                continue;
            };
            let k = self.kind(n);
            if matches!(k, "FromImportStmt" | "ImportName" | "ImportSpec") {
                let tokens = self.tokens(n);
                let alias =
                    |t: &[&str]| t.windows(2).find(|p| p[0] == "as").map(|p| p[1].to_owned());
                if k == "FromImportStmt" {
                    let module = self.text(n, "module");
                    let relative_level = tokens
                        .iter()
                        .skip(1)
                        .take_while(|t| matches!(**t, "." | "..."))
                        .map(|s| s.len())
                        .sum::<usize>()
                        .min(255) as u8;
                    for child in self.matching(n, "ImportAlias") {
                        let item = self.text(child, "name");
                        let name = alias(&self.tokens(child)).unwrap_or_else(|| item.clone());
                        rows.push(Signature {
                            local: local.0,
                            name,
                            import: Some(SignatureImport {
                                module: module.clone(),
                                relative_level,
                                item: Some(item),
                            }),
                            ..Default::default()
                        });
                    }
                    if tokens.contains(&"*") {
                        rows.push(Signature {
                            local: local.0,
                            name: String::new(),
                            import: Some(SignatureImport {
                                module,
                                relative_level,
                                item: None,
                            }),
                            ..Default::default()
                        });
                    }
                } else {
                    let (name, module) = if python {
                        let path = self.text(n, "name");
                        (alias(&tokens).unwrap_or_else(|| path.clone()), path)
                    } else {
                        let path = self.text(n, "path").trim_matches(['"', '`']).to_owned();
                        let name = match tokens.as_slice() {
                            [".", _] => String::new(),
                            [id, _] => id.to_string(),
                            _ => path.rsplit('/').next().unwrap_or("").to_string(),
                        };
                        (name, path)
                    };
                    rows.push(Signature {
                        local: local.0,
                        name,
                        import: Some(SignatureImport {
                            module,
                            relative_level: 0,
                            item: None,
                        }),
                        ..Default::default()
                    });
                }
                continue;
            } else if python && k == "DecoratedDef" {
                let decorators = self.text(n, "decorators");
                if let Some(target) = self.child(n, "target") {
                    for def in self.matching(target, "FuncDef") {
                        if decorators.contains("@property") {
                            properties.insert(def);
                        }
                        if decorators.contains("@staticmethod") {
                            static_methods.insert(def);
                        }
                    }
                }
            } else if matches!(k, "ClassDef" | "TypeSpec") {
                let name = self.text(n, "name");
                let mut fields = Vec::new();
                let mut bases = Vec::new();
                if python {
                    let text = self.text(n, "bases");
                    bases.extend(
                        text.trim_matches(['(', ')'])
                            .split(',')
                            .filter(|s| !s.is_empty() && !s.contains('='))
                            .map(str::to_owned),
                    );
                }
                if !python {
                    for f in self.matching(n, "FieldDecl") {
                        let tokens = self.tokens(f);
                        let Some((&field, rem)) = tokens.split_first() else {
                            continue;
                        };
                        if field == "*" || rem.is_empty() || rem[0] == "." {
                            bases.push(tokens.concat());
                        }
                        if field != "*" && !rem.is_empty() && rem[0] != "." {
                            let mut last = 0;
                            while tokens.get(last + 1) == Some(&",") && last + 2 < tokens.len() {
                                last += 2;
                            }
                            let ty = tokens[last + 1..].concat();
                            if let Some(id) = self.ids.local_of(f) {
                                for label in tokens[..=last].iter().step_by(2) {
                                    fields.push((label.to_string(), ty.clone(), id.0));
                                }
                            }
                        }
                    }
                }
                let type_params = if python {
                    self.child(n, "type-params")
                        .map(|p| self.generics(p))
                        .unwrap_or_default()
                } else if self.tokens(n).get(1) == Some(&"[") {
                    self.generics(n)
                } else {
                    Vec::new()
                };
                owner = name.clone();
                rows.push(Signature {
                    local: local.0,
                    name,
                    is_type: true,
                    type_params,
                    fields,
                    bases,
                    ..Default::default()
                });
            } else if matches!(k, "FuncDef" | "FuncDecl") {
                let mut params = Vec::new();
                if let Some(receiver) = self.child(n, "receiver") {
                    params = self.parameters(receiver, false);
                    let raw = self.tokens(receiver);
                    let ty = params.first().map_or_else(|| raw.concat(), |p| p.1.clone());
                    owner = ty
                        .trim_matches(['(', ')', '*'])
                        .split('[')
                        .next()
                        .unwrap_or("")
                        .to_string();
                }
                if let Some(p) = self.child(n, "params") {
                    params.extend(self.parameters(p, python));
                }
                if python
                    && !owner.is_empty()
                    && let Some(p) = params.first_mut()
                    && matches!(p.0.as_str(), "self" | "cls")
                {
                    p.1 = owner.clone();
                }
                let mut body = None;
                for s in self.arena.node_slots(n) {
                    if let DecodedSlot::BoundaryStub(i) = s.decode() {
                        body = Some(self.arena.boundary_stubs[i as usize].boundary_id.0);
                    }
                }
                let result = self
                    .text(n, if python { "ret" } else { "result" })
                    .trim_start_matches("->")
                    .to_string();
                let type_params = self
                    .child(n, "type-params")
                    .map(|p| self.generics(p))
                    .unwrap_or_default();
                rows.push(Signature {
                    local: local.0,
                    name: self.text(n, "name"),
                    owner: owner.clone(),
                    is_property: properties.contains(&n),
                    is_static: static_methods.contains(&n),
                    parameters: params,
                    result,
                    body,
                    type_params,
                    ..Default::default()
                });
                continue;
            } else if python && !owner.is_empty() && k == "AssignStmt" {
                let tokens = self.tokens(n);
                if let [field, op, tail @ ..] = tokens.as_slice()
                    && matches!(*op, ":" | "=")
                    && let Some(row) = rows.iter_mut().rev().find(|r| r.name == owner && r.is_type)
                {
                    let mut annotation = if *op == ":" {
                        tail.split(|s| *s == "=")
                            .next()
                            .unwrap_or_default()
                            .concat()
                    } else {
                        String::new()
                    };
                    if let Some(inner) = annotation
                        .strip_prefix("ClassVar[")
                        .or_else(|| annotation.strip_prefix("typing.ClassVar["))
                        .and_then(|s| s.strip_suffix(']'))
                    {
                        annotation = inner.to_owned();
                        row.static_fields.push(local.0);
                    } else if *op == "=" || tail.contains(&"=") {
                        row.static_fields.push(local.0);
                        if annotation.is_empty()
                            && let Some(end) = tail.iter().position(|&s| s == "(")
                        {
                            annotation = tail[..end].concat();
                        }
                    }
                    row.fields.push((field.to_string(), annotation, local.0));
                }
            }
            todo.extend(self.children(n).rev().map(|child| (child, owner.clone())));
        }
        rows
    }
}
