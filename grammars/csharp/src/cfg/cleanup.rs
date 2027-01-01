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
        cfg.branch_on(clause, V::Unknown, matched, next);
        cfg.resume(matched);
        if let Some(name) = binding.name() {
            let place = cfg.declare(binding.syntax(), name.text(text).to_owned());
            let mut exception = Inst::new(Op::CaughtException, []).bind(place);
            exception.ty = binding.field_type().ok().map(|t| spelling(t.syntax()));
            cfg.emit(binding.syntax(), exception);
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
                        let value = expression(cfg, expr.syntax());
                        let label = children(expr.syntax())
                            .into_iter()
                            .next()
                            .filter(|n| kind(n) == K::NameExpr)
                            .map(|n| spelling(&n))
                            .unwrap_or_default();
                        cfg.scoped_cleanup(expr.syntax(), label, value, asynchronous);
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

pub(super) fn declaration(cfg: &mut CfgBuilder<'_>, decl: &Node, using: Option<bool>) {
    let local = if kind(decl) == K::VarDecl {
        child(decl, K::LocalDecl)
    } else {
        Some(decl.clone())
    };
    let ty = local
        .as_ref()
        .and_then(|n| ast::LocalDecl::cast(n.clone()))
        .and_then(|d| d.field_type().ok())
        .map(|t| spelling(t.syntax()))
        .filter(|s| s != "var");
    let return_type = local.as_ref().and_then(|n| child(n, K::ReturnType));
    let by_ref = return_type
        .as_ref()
        .is_some_and(|ty| ty.child_at_slot(0, text).is_some());
    let tuple_type = return_type
        .and_then(|n| child(&n, K::Type))
        .and_then(|n| child(&n, K::TupleType));
    let Some(list) = local.and_then(|n| child(&n, K::Declarators)) else {
        return;
    };
    for var in children(&list).into_iter().filter_map(ast::Variable::cast) {
        let Ok(name) = var.name() else { continue };
        let value = var.value().map_or(V::Uninitialized, |init| {
            expr::contextual_expression(cfg, init.syntax(), ty.as_deref())
        });
        if let Some(pattern) = child(name.syntax(), K::Designation) {
            tuple::declare(cfg, &pattern, value);
            continue;
        }
        let value = if let Some(ty) = &tuple_type
            && value != V::Uninitialized
        {
            tuple::convert(cfg, ty, value)
        } else {
            value
        };
        let name = spelling(name.syntax());
        let target = if by_ref {
            cfg.declare_reference(var.syntax(), name.clone())
        } else {
            cfg.declare(var.syntax(), name.clone())
        };
        let mut copy = Inst::new(Op::Copy, [value]).bind(target);
        copy.ty = ty.clone();
        if let Some(id) = cfg.emit(var.syntax(), copy)
            && let Some(asynchronous) = using
        {
            cfg.scoped_cleanup(var.syntax(), name, V::Result(id), asynchronous);
        }
    }
}
