//! Go control flow. Lexical blocks delimit declarations, while defer belongs
//! to the entire function, including registrations inside branches and loops.
use super::*;
use expr::{Call, assertion, binary, condition, expr, location, read, write, zero};
use lignin_sem::{CfgNodeRole as Role, Destination};

struct Function {
    named: Vec<CfgPlace>,
    returns: Option<Id>,
    result: Option<CfgPlace>,
    active: BTreeMap<lignin_base::LocalNodeIndex, CfgPlace>,
    deferred: Vec<Deferred>,
    labels: BTreeMap<String, (Option<Id>, Option<Id>)>,
    fallthrough: Option<Id>,
    locals: BTreeSet<String>,
}

struct Deferred {
    flag: CfgPlace,
    call: Call,
    conditional: bool,
    repeated: bool,
}

impl Deferred {
    fn new(flag: CfgPlace, call: Call) -> Self {
        let mut conditional = false;
        let mut repeated = false;
        for parent in std::iter::successors(call.site.parent(), Node::parent) {
            match kind(&parent) {
                K::FuncDecl | K::FuncLit => break,
                K::ForStmt => repeated = true,
                K::IfStmt | K::CaseClause | K::CommClause => conditional = true,
                _ => {}
            }
        }
        Self {
            flag,
            call,
            conditional: conditional || repeated,
            repeated,
        }
    }
}

pub(crate) fn lower(cfg: &mut CfgBuilder<'_>, root: &Node) {
    let mut locals: BTreeSet<_> = capture::bindings(cfg, capture::PARAMS)
        .into_iter()
        .collect();
    for key in [capture::RECEIVER, capture::POINTER_RECEIVER] {
        for receiver in capture::bindings(cfg, key) {
            locals.insert(receiver.clone());
            let target = cfg.declare(root, receiver);
            let value = cfg.value(root, Op::Receiver, []);
            // Go permits dispatch on a nil pointer receiver. Preserve its
            // receiver identity while including the nil case at entry.
            if key == capture::POINTER_RECEIVER {
                let join = cfg.node(None);
                let present = cfg.node(None);
                let absent = cfg.node(None);
                cfg.branch_on(root, V::Unknown, present, absent);
                cfg.resume(present);
                cfg.assign(root, target.clone(), value);
                cfg.jump(join);
                cfg.resume(absent);
                cfg.emit(root, Inst::new(Op::Const(Constant::Null), []).bind(target));
                cfg.join(join);
            } else {
                cfg.assign(root, target, value);
            }
        }
    }
    let mut named = vec![];
    for (name, ty) in capture::results(cfg) {
        locals.insert(name.clone());
        let p = cfg.declare(root, name);
        let v = zero(cfg, root, &ty);
        write(cfg, root, Destination::Local(p.clone()), v, Some(ty));
        named.push(p)
    }
    let mut active = BTreeMap::new();
    let mut todo = vec![root.clone()];
    while let Some(n) = todo.pop() {
        match kind(&n) {
            K::DeferStmt => {
                if let Some(site) = cfg.local(&n) {
                    let flag = cfg.temporary("deferred".into());
                    cfg.emit(
                        root,
                        Inst::new(Op::Const(Constant::Bool(false)), []).bind(flag.clone()),
                    );
                    active.insert(site, flag);
                }
            }
            K::Block
            | K::LabeledStmt
            | K::IfStmt
            | K::ForStmt
            | K::SwitchStmt
            | K::CaseClause
            | K::SelectStmt
            | K::CommClause => todo.extend(children(&n)),
            _ => {}
        }
    }
    let thrown = cfg.routes.thrown;
    let returns = (!active.is_empty()).then(|| {
        let panic = cfg.node(None);
        cfg.routes.thrown = cfg.target(panic);
        cfg.node(None)
    });
    let mut f = Function {
        named,
        returns,
        result: None,
        active,
        deferred: vec![],
        labels: BTreeMap::new(),
        fallthrough: None,
        locals,
    };
    f.statements(cfg, children(root));
    if let Some(normal) = returns {
        cfg.jump(normal);
        let panic = cfg.routes.thrown.node;
        f.unwind(cfg, root, normal, panic, thrown)
    }
}

impl Function {
    fn return_stmt(&mut self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let rhs = child(n, K::ExprList)
            .as_ref()
            .map(children)
            .unwrap_or_default();
        let mut values = values(cfg, &rhs, self.named.len(), &[]);
        if !self.named.is_empty() {
            for (p, v) in self.named.iter().zip(values) {
                cfg.assign(n, p.clone(), v);
            }
            values = self.named.iter().cloned().map(V::Local).collect()
        }
        let value = tuple(cfg, n, values);
        if let Some(normal) = self.returns {
            let ret = cfg.value(n, Op::Return, Vec::from_iter(value.clone()));
            if value.is_some() && self.named.is_empty() {
                let p = self
                    .result
                    .get_or_insert_with(|| cfg.temporary("return".into()));
                cfg.assign(n, p.clone(), ret);
            }
            cfg.jump(normal);
        } else {
            cfg.return_value(n, value)
        }
    }

    /// Keep normal and exceptional continuations separate. A failed cleanup
    /// starts unwinding the remaining registrations, never itself. The guard
    /// also covers panic during evaluation of the saved receiver or arguments.
    fn unwind(
        &self,
        cfg: &mut CfgBuilder<'_>,
        root: &Node,
        mut normal: Id,
        mut panic: Id,
        thrown: lignin_sem::CfgTarget,
    ) {
        for deferred in self.deferred.iter().rev() {
            let Deferred { call, flag, .. } = deferred;
            let next = cfg.node(None);
            let failed = cfg.node(None);
            cfg.routes.thrown = cfg.target(failed);
            for (entry, exit) in [(normal, next), (panic, failed)] {
                cfg.resume(entry);
                if cfg.current.is_none() {
                    continue;
                }
                let run = cfg.node(None);
                cfg.branch_on(root, V::Local(flag.clone()), run, exit);
                let action = cfg.node(Some(&call.site));
                // Registration inside a branch can be skipped. After the
                // presence test, executing the registered action is mandatory.
                let registered = if deferred.conditional {
                    let registered = cfg.node(None);
                    cfg.edge(run, registered, Edge::ConditionalCleanup);
                    registered
                } else {
                    run
                };
                cfg.edge(registered, action, Edge::UnconditionalCleanup);
                cfg.resume(action);
                call.invoke(cfg);
                // A loop may have pushed this site more than once. Model
                // arbitrary earlier registrations without unrolling the loop.
                if deferred.repeated
                    && let Some(back) = cfg.current
                {
                    cfg.branch(back, action, Branch::LoopBack);
                }
                if entry == panic && call.recovers {
                    cfg.branch_on(&call.site, V::Unknown, next, failed);
                } else {
                    cfg.jump(exit)
                }
            }
            normal = next;
            panic = failed;
        }
        cfg.routes.thrown = thrown;
        cfg.resume(panic);
        if let Some(p) = cfg.current.take() {
            cfg.transfer(p, thrown, Edge::Exceptional)
        }
        cfg.resume(normal);
        let result = if self.named.is_empty() {
            self.result.clone().map(V::Local)
        } else {
            tuple(
                cfg,
                root,
                self.named.iter().cloned().map(V::Local).collect(),
            )
        };
        if let Some(v) = result {
            cfg.value(root, Op::ReturnCompleted, [v]);
        }
    }

    fn statements(&mut self, cfg: &mut CfgBuilder<'_>, stmts: Vec<Node>) {
        // Go labels include the following statement. Give labeled_block a
        // separate entry for it so forward jumps also lower that statement.
        let mut items = vec![];
        for mut n in stmts {
            while kind(&n) == K::LabeledStmt {
                let Some(next) = slot(&n, 2) else { break };
                items.push(n);
                n = next;
            }
            items.push(n);
        }
        cfg.labeled_block(
            &items,
            |s| (kind(s) == K::LabeledStmt).then(|| token(s, 0).map(|name| (s, name)))?,
            |c, s| self.statement(c, s),
        )
    }

    fn scoped(
        &mut self,
        cfg: &mut CfgBuilder<'_>,
        lower: impl FnOnce(&mut Self, &mut CfgBuilder<'_>),
    ) {
        let parent = std::mem::take(&mut self.locals);
        let scope = cfg.scope();
        lower(self, cfg);
        cfg.leave_scope(scope);
        self.locals = parent;
    }
    fn statement(&mut self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        if cfg.current.is_none() {
            cfg.omit(n);
            return;
        }
        match kind(n) {
            K::Block => self.scoped(cfg, |f, c| f.statements(c, children(n))),
            K::SimpleStmt => {
                if let Some(s) = slot(n, 0) {
                    self.statement(cfg, &s);
                    // The resource projection observes acquisition on the
                    // successful continuation of the whole statement.
                    if kind(&s) == K::AssignStmt && cfg.current.is_some() {
                        let done = cfg.node(Some(n));
                        cfg.join(done)
                    }
                }
            }
            K::AssignStmt | K::HeaderAssignStmt | K::ExprStmt | K::HeaderCondExpr => {
                self.simple(cfg, n)
            }
            K::VarDecl | K::ConstDecl => {
                for spec in children(n) {
                    let names = names(&spec);
                    let ty = source::spec_type(&spec);
                    let rhs = child(&spec, K::ExprList)
                        .as_ref()
                        .map(children)
                        .unwrap_or_default();
                    let mut vals =
                        values(cfg, &rhs, names.len(), std::slice::from_ref(&spec)).into_iter();
                    for name in names {
                        let v = vals
                            .next()
                            .unwrap_or_else(|| zero(cfg, &spec, ty.as_deref().unwrap_or_default()));
                        if name == "_" {
                            continue;
                        }
                        self.locals.insert(name.clone());
                        let p = if ty.as_deref().is_some_and(|ty| ty.starts_with('*'))
                            || takes_address(&rhs)
                        {
                            cfg.declare_reference(&spec, name)
                        } else {
                            cfg.declare(&spec, name)
                        };
                        write(cfg, &spec, Destination::Local(p), v, ty.clone())
                    }
                }
            }
            K::ReturnStmt => self.return_stmt(cfg, n),
            K::GoStmt => {
                if let Some(call) = slot(n, 1) {
                    expr(cfg, &call);
                }
            }
            K::DeferStmt => {
                if let Some(call) = slot(n, 1)
                    && kind(&call) == K::CallExpr
                    && let Some(flag) = cfg.local(n).and_then(|i| self.active.get(&i)).cloned()
                    && let Some(call) = Call::prepare(cfg, &call)
                    && cfg.current.is_some()
                {
                    cfg.emit(
                        n,
                        Inst::new(Op::Const(Constant::Bool(true)), []).bind(flag.clone()),
                    );
                    self.deferred.push(Deferred::new(flag, call))
                }
            }
            K::BranchStmt => self.jump(cfg, n),
            K::IfStmt | K::ForStmt | K::SwitchStmt | K::SelectStmt => self.scoped(cfg, |f, c| {
                if kind(n) != K::SelectStmt
                    && let Some(init) = slot(n, 1)
                {
                    f.statement(c, &init)
                }
                match kind(n) {
                    K::IfStmt => {
                        let (Some(cond), Some(body)) = (slot(n, 3), slot(n, 4)) else {
                            return;
                        };
                        let yes = c.node(None);
                        let no = c.node(None);
                        let done = c.node(None);
                        let test = unwrap_expr(cond);
                        if matches!(kind(&test), K::AndExpr | K::OrExpr) {
                            condition(c, &test, yes, no);
                        } else {
                            let v = expr(c, &test);
                            c.branch_on(n, v, yes, no)
                        }
                        c.resume(yes);
                        f.statement(c, &body);
                        c.jump(done);
                        c.resume(no);
                        if let Some(other) = children(n)
                            .into_iter()
                            .filter(|v| matches!(kind(v), K::Block | K::IfStmt))
                            .nth(1)
                        {
                            f.statement(c, &other)
                        }
                        c.join(done)
                    }
                    K::ForStmt => f.for_stmt(c, n),
                    _ => f.switch(c, n),
                }
            }),
            _ => {}
        }
    }

    fn jump(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let label = token(n, 1);
        let dest = match token(n, 0).as_deref() {
            Some("goto") => label.and_then(|s| cfg.label(&s)).map(|d| d.node),
            Some("break") => label.map_or_else(
                || cfg.routes.on_break.map(|d| d.node),
                |l| self.labels.get(&l)?.0,
            ),
            Some("continue") => label.map_or_else(
                || cfg.routes.on_continue.map(|d| d.node),
                |l| self.labels.get(&l)?.1,
            ),
            Some("fallthrough") => {
                if let (Some(from), Some(to)) = (cfg.current.take(), self.fallthrough) {
                    cfg.branch(from, to, Branch::Fallthrough)
                }
                return;
            }
            _ => None,
        };
        if let Some(to) = dest {
            cfg.jump(to)
        }
    }

    fn simple(&mut self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let a = assignment(n);
        if a.op.is_empty() || a.op == "<-" {
            let inputs = a
                .lhs
                .iter()
                .chain(&a.rhs)
                .map(|v| expr(cfg, v))
                .collect::<Vec<_>>();
            if a.op == "<-" {
                fallible(cfg, n, Op::Unknown, inputs);
            }
            return;
        }
        // Go assignment is two-phase: freeze all addresses and RHS values
        // before any store, including the old index in i, a[i] = ... .
        let mut dests: Vec<_> = a.lhs.iter().map(|lhs| location(cfg, lhs)).collect();
        if !matches!(a.op.as_str(), "=" | ":=") {
            if let (Some(lhs), Some(Some(d))) = (a.lhs.first(), dests.pop()) {
                let old = read(cfg, lhs, &d);
                let rhs = if let Some(r) = a.rhs.first() {
                    expr(cfg, r)
                } else {
                    cfg.value(n, Op::Const(Constant::Int(1)), [])
                };
                let op = match a.op.as_str() {
                    "++" => "+",
                    "--" => "-",
                    op => op.trim_end_matches('='),
                };
                let v = binary(cfg, n, op, old, rhs);
                write(cfg, lhs, d, v, None);
            }
            return;
        }
        let vals = values(cfg, &a.rhs, a.lhs.len(), &a.lhs);
        self.store(cfg, &a, dests, vals);
    }

    fn store(
        &mut self,
        cfg: &mut CfgBuilder<'_>,
        a: &Assignment,
        dests: Vec<Option<Destination>>,
        vals: Vec<V>,
    ) {
        for ((lhs, d), v) in a.lhs.iter().zip(dests).zip(vals) {
            let Some(mut d) = d else { continue };
            if a.op == ":="
                && let Destination::Local(p) = &d
                && self.locals.insert(p.name.clone())
            {
                d = Destination::Local(if takes_address(&a.rhs) {
                    cfg.declare_reference(lhs, p.name.clone())
                } else {
                    cfg.declare(lhs, p.name.clone())
                });
            }
            write(cfg, lhs, d, v, None);
        }
    }

    fn for_stmt(&mut self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let cond = slot(n, 3);
        let range = cond.as_ref().and_then(|c| {
            if kind(c) == K::RangeClause {
                return Some((slot(c, 1)?, vec![], false));
            }
            let a = assignment(c);
            if !a.range {
                return None;
            }
            Some((a.rhs.into_iter().next()?, a.lhs, a.op == ":="))
        });
        // Ranging over a nil slice or map is legal. The source itself is
        // the iterator, so no implicit dereference is needed on loop entry.
        let iter = range.as_ref().map(|(src, _, _)| expr(cfg, src));
        let header = cfg.structural_node(n, Role::LoopHeader);
        let start = cfg.structural_node(n, Role::LoopBody);
        let update = cfg.structural_node(n, Role::LoopUpdate);
        let done = cfg.structural_node(n, Role::LoopExit);
        let routes = cfg.routes;
        cfg.routes.on_break = Some(cfg.target(done));
        cfg.routes.on_continue = Some(cfg.target(update));
        if let Some(l) = label(n) {
            self.labels.insert(l, (Some(done), Some(update)));
        }
        cfg.join(header);
        if let Some(v) = &iter {
            let more = cfg.value(
                n,
                Op::IterationNext {
                    asynchronous: false,
                },
                [v.clone()],
            );
            cfg.branch_on(n, more, start, done)
        } else if let Some(c) = cond {
            condition(cfg, &c, start, done)
        } else {
            cfg.jump(start)
        }
        cfg.resume(start);
        if let (Some((_, lhs, declare)), Some(v)) = (range, iter) {
            for (i, l) in lhs.iter().enumerate() {
                if spelling(l) == "_" {
                    continue;
                }
                let value = cfg.value(
                    l,
                    if i == 0 {
                        Op::Unknown
                    } else {
                        Op::IterationValue
                    },
                    [v.clone()],
                );
                let d = if declare {
                    Some(Destination::Local(cfg.declare(l, spelling(l))))
                } else {
                    location(cfg, l)
                };
                if let Some(d) = d {
                    write(cfg, l, d, value, None)
                }
            }
        }
        if let Some(body) = child(n, K::Block) {
            self.statement(cfg, &body)
        }
        cfg.join(update);
        if let Some(post) = slot(n, 5) {
            self.statement(cfg, &post)
        }
        if let Some(back) = cfg.current.take() {
            cfg.branch(back, header, Branch::LoopBack)
        }
        cfg.routes = routes;
        cfg.resume(done);
    }

    fn switch(&mut self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let select = kind(n) == K::SelectStmt;
        let cases: Vec<_> = children(n)
            .into_iter()
            .filter(|c| matches!(kind(c), K::CaseClause | K::CommClause))
            .collect();
        let done = cfg.structural_node(n, Role::SwitchJoin);
        let routes = cfg.routes;
        let fallthrough = self.fallthrough;
        cfg.routes.on_break = Some(cfg.target(done));
        if let Some(l) = label(n) {
            self.labels.insert(l, (Some(done), None));
        }
        let mut binding = None;
        let mut type_switch = false;
        let tag = slot(n, 3).filter(|_| !select).map(|c| {
            let test = if kind(&c) == K::HeaderAssignStmt {
                let a = assignment(&c);
                binding = a.lhs.into_iter().next();
                a.rhs.into_iter().next().unwrap_or(c)
            } else {
                unwrap_expr(c)
            };
            type_switch = assertion(&test).is_some_and(|(_, ty)| ty == "type");
            expr(cfg, &test)
        });
        let entries: Vec<_> = cases.iter().map(|c| cfg.node(Some(c))).collect();
        let mut default = None;
        let mut types = BTreeMap::new();
        let mut communications = BTreeMap::new();
        if select {
            // Go evaluates all channels and send values once, in source
            // order. Receive destinations are evaluated only if selected.
            for (case, &entry) in cases.iter().zip(&entries) {
                if let Some(head) = children(case).into_iter().next()
                    && matches!(kind(&head), K::AssignStmt | K::ExprStmt)
                    && let Some(comm) = Communication::prepare(cfg, &head)
                {
                    communications.insert(entry, comm);
                }
            }
            if let Some(from) = cfg.emit(n, Inst::new(Op::Switch, [])) {
                for (case, &entry) in cases.iter().zip(&entries) {
                    if token(case, 0).as_deref() == Some("default") {
                        cfg.branch(from, entry, Branch::Default)
                    } else {
                        cfg.edge(from, entry, Edge::Normal)
                    }
                }
                cfg.current = None;
            }
        } else {
            for (case, &entry) in cases.iter().zip(&entries) {
                let Some(list) =
                    child(case, K::CaseLabel).and_then(|l| child(&l, K::TypeOrExprList))
                else {
                    default = Some(entry);
                    continue;
                };
                let tests = children(&list);
                for test in &tests {
                    let next = cfg.node(None);
                    if let Some(v) = &tag {
                        let test_value = if type_switch && spelling(test) != "nil" {
                            let ty = spelling(test);
                            if tests.len() == 1 {
                                types.insert(entry, ty.clone());
                            }
                            cfg.value(test, Op::TypeTest(ty), [v.clone()])
                        } else {
                            let rhs = expr(cfg, test);
                            cfg.value(test, Op::Binary(Binary::Eq), [v.clone(), rhs])
                        };
                        cfg.branch_on(test, test_value, entry, next)
                    } else {
                        condition(cfg, test, entry, next)
                    }
                    cfg.resume(next)
                }
            }
            if let Some(from) = cfg.current.take() {
                cfg.branch(from, default.unwrap_or(done), Branch::Default)
            }
        }
        for (i, (case, &entry)) in cases.iter().zip(&entries).enumerate() {
            cfg.resume(entry);
            self.fallthrough = entries.get(i + 1).copied();
            self.scoped(cfg, |f, c| {
                if let (Some(lhs), Some(value)) = (&binding, &tag) {
                    let p = c.declare(case, spelling(lhs));
                    write(
                        c,
                        case,
                        Destination::Local(p),
                        value.clone(),
                        types.get(&entry).cloned(),
                    );
                }
                let mut body = children(case);
                if let Some(comm) = communications.remove(&entry) {
                    let head = body.remove(0);
                    comm.execute(f, c, &head);
                }
                f.statements(c, body);
            });
            cfg.jump(done);
        }
        self.fallthrough = fallthrough;
        cfg.routes = routes;
        cfg.resume(done)
    }
}

enum Communication {
    Send(V, V),
    Receive(V, Assignment),
}

impl Communication {
    fn prepare(cfg: &mut CfgBuilder<'_>, head: &Node) -> Option<Self> {
        let mut a = assignment(head);
        if a.op == "<-" {
            let channel = expr(cfg, a.lhs.first()?);
            return Some(Self::Send(channel, expr(cfg, a.rhs.first()?)));
        }
        let receive = if a.op.is_empty() {
            a.lhs.pop()?
        } else {
            a.rhs.first()?.clone()
        };
        let receive = unwrap_expr(receive);
        if kind(&receive) != K::UnaryExpr || token(&receive, 0).as_deref() != Some("<-") {
            return None;
        }
        Some(Self::Receive(expr(cfg, &slot(&receive, 1)?), a))
    }
    fn execute(self, f: &mut Function, cfg: &mut CfgBuilder<'_>, head: &Node) {
        match self {
            Self::Send(ch, v) => {
                fallible(cfg, head, Op::Unknown, [ch, v]);
            }
            Self::Receive(ch, a) => {
                let vals = a
                    .lhs
                    .iter()
                    .map(|n| cfg.value(n, Op::Unknown, [ch.clone()]))
                    .collect();
                let dests = a.lhs.iter().map(|lhs| location(cfg, lhs)).collect();
                f.store(cfg, &a, dests, vals)
            }
        }
    }
}

fn takes_address(rhs: &[Node]) -> bool {
    rhs.iter()
        .any(|r| kind(r) == K::UnaryExpr && token(r, 0).as_deref() == Some("&"))
}

fn label(n: &Node) -> Option<String> {
    let p = n.parent()?;
    (kind(&p) == K::LabeledStmt).then(|| token(&p, 0))?
}

fn values(cfg: &mut CfgBuilder<'_>, rhs: &[Node], count: usize, targets: &[Node]) -> Vec<V> {
    if let [r] = rhs
        && count > 1
    {
        if let Some(pair) = expr::file_result(cfg, r, targets.first().unwrap_or(r)) {
            return pair;
        }
        if let Some((base, ty)) = assertion(r) {
            let v = expr(cfg, &base);
            let ok = cfg.value(r, Op::TypeTest(ty.clone()), [v.clone()]);
            let value = cfg.value(r, Op::Cast { ty, safe: true }, [v]);
            return vec![value, ok];
        }
        let v = expr(cfg, r);
        if matches!(kind(r), K::IndexOrTypeArgsExpr | K::UnaryExpr) {
            return vec![v.clone(), cfg.value(r, Op::Unknown, [v])];
        }
        return (0..count)
            .map(|i| {
                cfg.value(
                    targets.get(i).unwrap_or(r),
                    Op::TupleElement(i.to_string()),
                    [v.clone()],
                )
            })
            .collect();
    }
    rhs.iter().map(|r| expr(cfg, r)).collect()
}
