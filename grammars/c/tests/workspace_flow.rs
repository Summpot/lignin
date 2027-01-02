#![cfg(feature = "workspace")]
use lignin_base::{BoundaryId, FileId, TextRange, TextSize};
use lignin_db::{BodyAnalysis, DatalogSession, RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_lang_c::{CLanguage, executable_bodies};
use lignin_ql::{active_predicate_names, parse_ligq, plan_active_predicates};
use lignin_sem::flow::{Nullness::*, Target};

fn files(sources: &[&str]) -> (Workspace, Vec<FileId>) {
    let mut ws = Workspace::new();
    let lang = ws.register::<CLanguage>().unwrap();
    let ids = sources
        .iter()
        .enumerate()
        .map(|(i, src)| {
            ws.add_file(
                VfsPath::new(format!("{i}.c")),
                RootKind::Workspace,
                lang,
                src,
            )
        })
        .collect();
    (ws, ids)
}
fn id(s: &WorkspaceSnapshot, f: FileId, i: usize) -> BoundaryId {
    let t = s.tree(f).unwrap();
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    executable_bodies(f, t)[i].id.boundary
}
fn analyze(s: &WorkspaceSnapshot, f: FileId, i: usize) -> std::sync::Arc<BodyAnalysis> {
    s.analyze_body(f, id(s, f, i)).unwrap()
}

#[test]
fn address_arguments_receive_the_callees_pointee_postcondition() {
    let (ws, f) = files(&[
        "void clear(int **out){*out=0;} int *pass(int *p){return p;}",
        "void use(void){int x; int *p=&x; clear(&p); *p;} int run(void){return *pass(0);}",
    ]);
    let s = ws.snapshot();
    let clear = analyze(&s, f[0], 0);
    assert_eq!(
        clear.flow.summary.ensures.get(&Target::Argument(0)),
        Some(&Null)
    );
    for i in 0..2 {
        let a = analyze(&s, f[1], i);
        assert_eq!(a.callees.len(), 1);
        assert_eq!(
            a.flow.dereferences.values().last(),
            Some(&Null),
            "{:?}",
            a.ssa.instructions
        );
    }
}

#[test]
fn prototypes_resolve_definitions_and_static_stays_in_its_unit() {
    let (ws, f) = files(&[
        "static int *hidden(void){return NULL;} int *api(void){return hidden();}",
        "extern int *api(void); int use(void){ return *api(); } int other(void){ return *hidden(); }",
        "static int *hidden(void){static int x; return &x;} int run(void){return *hidden();}",
    ]);
    let s = ws.snapshot();
    for file in [f[0], f[2]] {
        let local = analyze(&s, file, 1);
        assert!(local.callees.values().any(|id| id.file == file));
    }
    let use_api = analyze(&s, f[1], 0);
    assert!(use_api.callees.values().any(|id| id.file == f[0]));
    assert_eq!(use_api.flow.dereferences.values().next(), Some(&Null));
    assert!(analyze(&s, f[1], 1).callees.is_empty());
    assert_eq!(
        analyze(&s, f[2], 1).flow.dereferences.values().next(),
        Some(&NonNull)
    );
}

#[test]
fn recursive_summaries_cross_translation_units() {
    let (ws, f) = files(&[
        "void a(int *p,int stop){if(stop){if(!p)abort();}else b(p);}",
        "void b(int *p){a(p,1);} int run(int *p){b(p); return *p;}",
    ]);
    let s = ws.snapshot();
    let a = analyze(&s, f[0], 0);
    let b = analyze(&s, f[1], 0);
    assert!(a.converged && a.iterations >= 2 && b.iterations == a.iterations);
    assert_eq!(
        b.flow.summary.ensures.get(&Target::Argument(0)),
        Some(&NonNull)
    );
    assert_eq!(
        analyze(&s, f[1], 1).flow.dereferences.values().next(),
        Some(&NonNull)
    );
}

#[test]
fn edits_retract_caller_proofs_and_update_projected_facts() {
    let source = "void check(int *p){if(!p)abort();}";
    let guard = "if(!p)abort();";
    let (mut ws, f) = files(&[source, "int run(int *x){check(x);return *x;}"]);
    let old = ws.snapshot();
    let run = id(&old, f[1], 0);
    let old_result = analyze(&old, f[1], 0);
    assert_eq!(old_result.flow.dereferences.values().next(), Some(&NonNull));
    let program = parse_ligq(
        r#"(query
        (ssa_op ?site "Load")
        (flow_deref ?site "Maybe")
        (cfg_node_syntax ?site ?syntax)
        (emit-diagnostic :kind "possible-null" :node ?syntax))"#,
    )
    .unwrap();
    let head = &program.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&old, &program).unwrap();
    assert_eq!(session.engine.relation_len(head), 0);
    let start = source.find(guard).unwrap() as u32;
    ws.edit_file(
        f[0],
        TextRange::new(TextSize(start), TextSize(start + guard.len() as u32)),
        "",
    );
    let new = ws.snapshot();
    assert_eq!(
        new.analyze_body(f[1], run)
            .unwrap()
            .flow
            .dereferences
            .values()
            .next(),
        Some(&Maybe)
    );
    assert_eq!(
        old.analyze_body(f[1], run)
            .unwrap()
            .flow
            .dereferences
            .values()
            .next(),
        Some(&NonNull)
    );
    session
        .sync_from_snapshot(
            &new,
            &active_predicate_names(&program),
            &plan_active_predicates(&program),
        )
        .unwrap();
    assert_eq!(session.engine.relation_len(head), 1);
    assert_eq!(
        DatalogSession::run_program(&new, &program)
            .unwrap()
            .engine
            .relation_len(head),
        1
    );
}
