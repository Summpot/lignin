//! Compile recognizers separately from recovering tree rules. A predicate
//! always returns a cursor or failure, never a partial tree.
use super::{BTreeMap, BTreeSet, LowerError, split_top_sexpr_args};
use lignin_base::peg::{Arg, Op};
use lignin_grammar_ir::{CompiledPredicates, ParamType, PredicateForm, RuleItem, RuleParam};

type Entries = BTreeMap<String, (u32, Option<ParamType>)>;

pub(super) fn compile(
    rules: &[PredicateForm],
    tokens: &BTreeMap<String, u16>,
    literals: &BTreeMap<String, u16>,
    parser_rules: &BTreeMap<String, u16>,
) -> Result<CompiledPredicates, LowerError> {
    let mut entries = Entries::new();
    for (i, p) in rules.iter().enumerate() {
        let sig = (i as u32, p.param.as_ref().map(|p| p.ty));
        if tokens.contains_key(&p.name)
            || parser_rules.contains_key(&p.name)
            || entries.insert(p.name.clone(), sig).is_some()
        {
            return Err(LowerError::Predicate(format!("duplicate rule {}", p.name)));
        }
    }
    let mut strings = Vec::new();
    let mut code = vec![Op::Fail; rules.len()];
    for (i, p) in rules.iter().enumerate() {
        let mut compiler = Compiler {
            code: &mut code,
            strings: &mut strings,
            tokens,
            literals,
            entries: &entries,
            rule: p,
        };
        let body = compiler
            .expr(&p.body, false)
            .map_err(|e| LowerError::Predicate(format!("{}: {e}", p.name)))?;
        code[i] = Op::Rule { body, memo: false };
    }
    analyze(&mut code, rules)?;
    Ok(CompiledPredicates {
        ops: code,
        strings,
        entries,
    })
}

fn call(entries: &Entries, name: &str, arg: Arg, param: Option<ParamType>) -> Result<Op, String> {
    let &(rule, expected) = entries
        .get(name)
        .ok_or_else(|| format!("unknown predicate {name}"))?;
    check_type(name, expected, arg, param)?;
    Ok(Op::Call(rule, arg))
}

fn check_type(
    name: &str,
    expected: Option<ParamType>,
    arg: Arg,
    param: Option<ParamType>,
) -> Result<(), String> {
    let actual = match arg {
        Arg::Empty => None,
        Arg::Scalar(_) | Arg::Kind | Arg::Length => Some(ParamType::Scalar),
        Arg::Text => Some(ParamType::Text),
        Arg::Symbols => Some(ParamType::Symbols),
        Arg::Param => param,
    };
    if actual != expected {
        let describe = |ty| match ty {
            None => "no argument",
            Some(ParamType::Scalar) => "scalar",
            Some(ParamType::Text) => "text",
            Some(ParamType::Symbols) => "symbols",
        };
        return Err(format!(
            "wrong argument to {name}, expected {}, found {}",
            describe(expected),
            describe(actual)
        ));
    }
    Ok(())
}

pub(super) type Params<'a> = BTreeMap<&'a str, &'a RuleParam>;

pub(super) fn parser_argument(
    params: &Params<'_>,
    caller: &str,
    callee: &str,
    item: &RuleItem,
) -> Result<Option<Arg>, LowerError> {
    let args = match item {
        RuleItem::Call { args, .. } => args.as_slice(),
        _ => &[],
    };
    let param = params.get(caller).copied();
    let arg = argument(param, args).map_err(LowerError::Predicate)?;
    check_type(
        callee,
        params.get(callee).map(|p| p.ty),
        arg,
        param.map(|p| p.ty),
    )
    .map_err(LowerError::Predicate)?;
    Ok((arg != Arg::Empty).then_some(arg))
}

fn argument(param: Option<&RuleParam>, args: &[RuleItem]) -> Result<Arg, String> {
    match args {
        [] => Ok(Arg::Empty),
        [RuleItem::Number(n)] => Ok(Arg::Scalar(*n)),
        [RuleItem::TokenOrRule(id)] if param.is_some_and(|p| p.name == *id) => Ok(Arg::Param),
        [RuleItem::Call { name, args, named }] if args.is_empty() && named.is_empty() => {
            match name.as_str() {
                "text" => Ok(Arg::Text),
                "kind" => Ok(Arg::Kind),
                "length" => Ok(Arg::Length),
                "symbols" => Ok(Arg::Symbols),
                _ => Err(format!("unknown predicate argument {name}")),
            }
        }
        _ => Err("expected zero or one scalar, text or symbols argument".into()),
    }
}

pub(super) fn entry(
    entries: &Entries,
    args: &str,
    param: Option<&RuleParam>,
) -> Result<Op, String> {
    let args = split_top_sexpr_args(args);
    let arg = match args.as_slice() {
        [_] => Arg::Empty,
        [_, "(kind)"] => Arg::Kind,
        [_, "(length)"] => Arg::Length,
        [_, "(text)"] => Arg::Text,
        [_, "(symbols)"] => Arg::Symbols,
        [_, n] if param.is_some_and(|p| p.name == *n) => Arg::Param,
        [_, n] => Arg::Scalar(
            n.parse()
                .map_err(|_| format!("invalid predicate argument {n}"))?,
        ),
        _ => return Err("expected (matches Predicate [argument])".into()),
    };
    call(entries, args[0], arg, param.map(|p| p.ty))
}

struct Compiler<'a> {
    code: &'a mut Vec<Op>,
    strings: &'a mut Vec<String>,
    tokens: &'a BTreeMap<String, u16>,
    literals: &'a BTreeMap<String, u16>,
    entries: &'a Entries,
    rule: &'a PredicateForm,
}

impl Compiler<'_> {
    fn push(&mut self, op: Op) -> u32 {
        let id = self.code.len() as u32;
        self.code.push(op);
        id
    }

    fn token(&self, name: &str) -> Result<u16, String> {
        self.tokens
            .get(name)
            .copied()
            .ok_or_else(|| format!("unknown token {name}"))
    }

    fn param(&self, id: &str, ty: ParamType) -> Result<(), String> {
        if self
            .rule
            .param
            .as_ref()
            .is_some_and(|p| p.name == id && p.ty == ty)
        {
            Ok(())
        } else {
            Err(format!("expected {ty:?} parameter {id}"))
        }
    }

    fn expr(&mut self, item: &RuleItem, can_cut: bool) -> Result<u32, String> {
        use RuleItem::*;
        let param = self.rule.param.as_ref().map(|p| p.ty);
        let op = match item {
            Literal(lit) => Op::Token(
                *self
                    .literals
                    .get(lit)
                    .ok_or_else(|| format!("unknown literal {lit:?}"))?,
            ),
            TokText { kind, text } => {
                let id = self
                    .strings
                    .iter()
                    .position(|s| s == text)
                    .unwrap_or_else(|| {
                        self.strings.push(text.clone());
                        self.strings.len() - 1
                    });
                Op::TokText(self.token(kind)?, id as u32)
            }
            TokenOrRule(n) if n == "_" => Op::Any,
            TokenOrRule(n) if self.tokens.contains_key(n) => Op::Token(self.tokens[n]),
            TokenOrRule(n) => call(self.entries, n, Arg::Empty, param)?,
            Seq(items) => {
                let (last, prefix) = items.split_last().ok_or("empty predicate sequence")?;
                let mut right = self.expr(last, can_cut)?;
                for it in prefix.iter().rev() {
                    let left = self.expr(it, can_cut)?;
                    right = self.push(Op::Seq(left, right));
                }
                return Ok(right);
            }
            Alt(items) if !items.is_empty() => {
                // Even the last arm has its own frame, so its cut cannot commit an outer choice.
                let mut right = self.push(Op::Fail);
                for it in items.iter().rev() {
                    let left = self.expr(it, true)?;
                    right = self.push(Op::Choice(left, right));
                }
                return Ok(right);
            }
            Optional(it) => Op::Optional(self.expr(it, can_cut)?),
            RepeatZero(it) => Op::Repeat(self.expr(it, can_cut)?),
            RepeatOne(it) => {
                let body = self.expr(it, can_cut)?;
                let rest = self.push(Op::Repeat(body));
                Op::Seq(body, rest)
            }
            Call { name, args, named } if named.is_empty() => {
                match (name.as_str(), args.as_slice()) {
                    ("cut", []) if can_cut => Op::Cut,
                    ("cut", _) => return Err("cut requires an enclosing alt".into()),
                    ("at-eof", []) => Op::Eof,
                    ("has-preceding-newline", []) => Op::Newline,
                    ("is-joint-with-prev", []) => Op::Joint,
                    ("eq", [TokenOrRule(p), Number(n)]) => {
                        self.param(p, ParamType::Scalar)?;
                        Op::Equal(*n)
                    }
                    ("eq", [TokenOrRule(p), TokenOrRule(kind)]) => {
                        self.param(p, ParamType::Scalar)?;
                        Op::Equal(self.token(kind)? as u32)
                    }
                    ("shorter-than", [TokenOrRule(p), rest @ ..]) => {
                        self.param(p, ParamType::Scalar)?;
                        let scale = match rest {
                            [] => 1,
                            [Number(n)] if *n > 0 => *n,
                            _ => return Err("expected optional positive length multiplier".into()),
                        };
                        Op::ShorterThan(scale)
                    }
                    ("at-top", [TokenOrRule(p)]) => {
                        self.param(p, ParamType::Symbols)?;
                        Op::AtTop
                    }
                    ("same", [TokenOrRule(p)]) => {
                        self.param(p, ParamType::Text)?;
                        Op::SameText
                    }
                    ("has", [TokenOrRule(p), Number(class)]) => {
                        self.param(p, ParamType::Symbols)?;
                        Op::Has(*class)
                    }
                    ("bind", [TokenOrRule(kind), Number(class)]) => Op::Bind {
                        kind: self.token(kind)?,
                        class: *class,
                    },
                    ("symbol-scope", [body]) => Op::Scope(self.expr(body, can_cut)?),
                    ("ahead" | "not", [body]) => Op::Look {
                        body: self.expr(body, false)?,
                        negative: name == "not",
                    },
                    _ => call(
                        self.entries,
                        name,
                        argument(self.rule.param.as_ref(), args)?,
                        param,
                    )?,
                }
            }
            _ => return Err(format!("invalid predicate expression {item:?}")),
        };
        Ok(self.push(op))
    }
}

/// Nullability includes lookahead and data checks, which may succeed without
/// consuming. Analyze the instruction graph iteratively, including indirect calls.
fn analyze(code: &mut [Op], rules: &[PredicateForm]) -> Result<(), LowerError> {
    let mut nullable = vec![false; code.len()];
    loop {
        let mut changed = false;
        for (i, &op) in code.iter().enumerate() {
            if nullable[i] {
                continue;
            }
            let n = |id: u32| nullable[id as usize];
            let yes = match op {
                Op::Rule { body, .. } | Op::Call(body, _) | Op::Scope(body) => n(body),
                Op::Seq(a, b) => n(a) && n(b),
                Op::Choice(a, b) => n(a) || n(b),
                Op::Optional(_)
                | Op::Repeat(_)
                | Op::Look { .. }
                | Op::Cut
                | Op::Equal(_)
                | Op::ShorterThan(_)
                | Op::AtTop
                | Op::Eof
                | Op::Joint
                | Op::Newline
                | Op::Has(_) => true,
                _ => false,
            };
            if yes {
                nullable[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for (idx, rule) in rules.iter().enumerate() {
        let Op::Rule { body, .. } = code[idx] else {
            unreachable!()
        };
        let mut recursive = false;
        let mut writes = false;
        let mut seen = BTreeSet::new();
        let mut stack = vec![(body, true)];
        while let Some((id, leading)) = stack.pop() {
            if !seen.insert((id, leading)) {
                continue;
            }
            match code[id as usize] {
                Op::Call(target, _) if target as usize == idx => {
                    if leading {
                        return Err(LowerError::Predicate(format!(
                            "left recursion in {}",
                            rule.name
                        )));
                    }
                    recursive = true;
                }
                Op::Rule { body, .. }
                | Op::Call(body, _)
                | Op::Scope(body)
                | Op::Look { body, .. }
                | Op::Optional(body) => stack.push((body, leading)),
                Op::Repeat(body) => {
                    if nullable[body as usize] {
                        return Err(LowerError::Predicate(format!(
                            "nullable repetition in {}",
                            rule.name
                        )));
                    }
                    stack.push((body, leading));
                }
                Op::Seq(a, b) | Op::Choice(a, b) => {
                    stack.push((a, leading));
                    stack.push((
                        b,
                        leading
                            && (matches!(code[id as usize], Op::Choice(..))
                                || nullable[a as usize]),
                    ));
                }
                Op::Bind { .. } => writes = true,
                _ => {}
            }
        }
        // A cursor-only memo entry cannot replay symbol mutations.
        code[idx] = Op::Rule {
            body,
            memo: recursive && !writes,
        };
    }
    Ok(())
}
