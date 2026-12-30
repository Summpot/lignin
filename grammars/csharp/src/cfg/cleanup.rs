use super::*;

pub(super) fn try_stmt(cfg: &mut CfgBuilder<'_>, stmt: &ast::TryStmt) {
    let clauses = children(stmt.syntax());
    let scope = cfg.scope();
    if let Some(clause) = clauses.iter().find(|c| kind(c) == K::FinallyClause)
        && let Some(block) = child(clause, K::Block)
    {
        cfg.protect(Some(clause), move |cfg| statement(cfg, &block));
    }
    cfg.try_catch(
        |cfg| {
            if let Ok(block) = stmt.body() {
                statement(cfg, block.syntax());
            }
        },
        clauses.into_iter().filter_map(ast::CatchClause::cast),
        select_handler,
        |cfg, handler| {
            if let Ok(body) = handler.body() {
                statement(cfg, body.syntax());
            }
        },
    );
    cfg.leave_scope(scope);
}

fn select_handler(cfg: &mut CfgBuilder<'_>, handler: &ast::CatchClause, next: Id) {
    let clause = handler.syntax();
    if let Some(binding) = handler.binding() {
        let matched = cfg.node(Some(clause));
        cfg.branch_on(clause, CfgCondition::Boolean, matched, next);
        cfg.resume(matched);
        if let Some(name) = binding.name() {
            cfg.declare(binding.syntax(), name.text(text).to_owned());
        }
    }
    if let Some(filter) = child(clause, K::WhenClause).and_then(ast::WhenClause::cast)
        && let Ok(test) = filter.condition()
    {
        // A throwing C# exception filter is a failed match.
        cfg.routes.thrown = cfg.target(next);
        let yes = cfg.node(None);
        condition(cfg, test.syntax(), yes, next);
        cfg.resume(yes);
    }
}

pub(super) fn using_stmt(cfg: &mut CfgBuilder<'_>, stmt: &ast::UsingStmt) {
    let asynchronous = stmt.field_async().is_some();
    match stmt.value() {
        Ok(ast::UsingForm::VarDecl(decl)) => {
            declaration(cfg, decl.syntax(), Some(asynchronous));
        }
        Ok(ast::UsingForm::UsingScope(scope)) => {
            let mark = cfg.scope();
            if let Ok(resource) = scope.resource() {
                match resource {
                    ast::ForInit::LocalDecl(decl) => {
                        declaration(cfg, decl.syntax(), Some(asynchronous))
                    }
                    ast::ForInit::ExprList(expr) => {
                        expression(cfg, expr.syntax());
                        // using (x) captures the value of x, even if the body reassigns it.
                        let target = CfgPlace {
                            name: spelling(expr.syntax()),
                            declaration: cfg.local(expr.syntax()),
                        };
                        assignment(
                            cfg,
                            expr.syntax(),
                            target,
                            Some(expr.syntax()),
                            Some(asynchronous),
                        );
                    }
                }
            }
            if let Ok(body) = scope.body() {
                statement(cfg, body.syntax());
            }
            cfg.leave_scope(mark);
        }
        Err(_) => {}
    }
}

pub(super) fn assignment(
    cfg: &mut CfgBuilder<'_>,
    site: &Node,
    target: CfgPlace,
    value: Option<&Node>,
    using: Option<bool>,
) {
    cfg.emit(
        site,
        Op::Assign {
            target: target.clone(),
            value: value.and_then(|v| expr::value_origin(cfg, v)),
            source: value.and_then(|v| copied_place(cfg, v)),
        },
    );
    if let Some(asynchronous) = using {
        cfg.scoped_resource(site, target, asynchronous);
    }
}

pub(super) fn declaration(cfg: &mut CfgBuilder<'_>, decl: &Node, using: Option<bool>) {
    let local = if kind(decl) == K::VarDecl {
        child(decl, K::LocalDecl)
    } else {
        Some(decl.clone())
    };
    let Some(list) = local.and_then(|n| child(&n, K::Declarators)) else {
        return;
    };
    for var in children(&list).into_iter().filter_map(ast::Variable::cast) {
        let Ok(name) = var.name() else { continue };
        let value = var.value().map(syntax);
        if let Some(value) = &value {
            expression(cfg, value);
        }
        // Registration follows successful initialization. A later initializer can
        // therefore unwind the preceding declarators but never itself.
        let target = cfg.declare(var.syntax(), spelling(name.syntax()));
        assignment(cfg, var.syntax(), target, value.as_ref(), using);
    }
}
