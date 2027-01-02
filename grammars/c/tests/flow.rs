#![cfg(feature = "sem")]
use lignin_base::FileId;
use lignin_lang_c::{CDeclaration, executable_bodies, parse_c, parse_c_written};
use lignin_sem::{
    CfgBranchKind, CfgNodeId, Opcode as Op,
    flow::{Calls, Member, Nullness::*, Target, analyze_null_diagnostics},
    ssa::SsaBody,
};

fn bodies(src: &str) -> Vec<SsaBody> {
    let tree = parse_c(src);
    assert!(tree.diagnostics.is_empty(), "{src} {:?}", tree.diagnostics);
    executable_bodies(FileId(1), &tree)
        .iter()
        .map(|b| b.ssa())
        .collect()
}
fn body(src: &str) -> SsaBody {
    bodies(src).remove(0)
}
fn call(b: &SsaBody, name: &str) -> CfgNodeId {
    b.instructions
        .iter()
        .find_map(|(&k, i)| matches!(&i.op,Op::Call{name:n,..} if n==name).then_some(k))
        .unwrap()
}

#[test]
fn definitions_and_old_style_parameter_lists() {
    let src = "int f(int *); static int f(int *p) {return *p;} int (*factory(int x))(int) {return NULL;} int (g)(void){return 1;} int h(p, n) int *p; int n; {return p[n];}";
    let t = parse_c(src);
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    let b = executable_bodies(FileId(2), &t);
    assert_eq!(b.len(), 4);
    assert!(matches!(b[0].declaration, CDeclaration::Function(_)));
    assert!(matches!(b[1].declaration, CDeclaration::Indirect(_)));
    assert!(matches!(b[2].declaration, CDeclaration::Grouped(_)));
    assert_eq!(b[2].ssa().signature.name, "g");
    assert!(b[2].ssa().signature.parameters.is_empty());
    assert_eq!(b[1].ssa().signature.parameters.len(), 1);
    let sig = b[3].ssa().signature;
    assert_eq!(sig.parameters[0].name, "p");
    assert_eq!(sig.parameters[0].ty, "int*");
    assert_eq!(sig.parameters[1].name, "n");
    assert_ne!(b[0].ssa().signature.owner, sig.owner);
    let written = "#if 0\nint off(void){return 0;}\n#endif\nint on(void){return 1;}";
    assert_eq!(bodies(written).len(), 1);
    assert_eq!(
        executable_bodies(FileId(1), &parse_c_written(written)).len(),
        2
    );
}

#[test]
fn null_guards_short_circuit_ternary_and_comma() {
    let b = body(
        "int f(struct S *p) {
        p->first; if (p) p->a; if (!p) p->b; if (p!=NULL) p->c;
        if(p==NULL) p->d; if(p!=0) p->e;
        p && p->f; !p || p->g; return (p ? p->h : 0); }",
    );
    let r = analyze_null_diagnostics(&b, &Calls::new(), &Default::default());
    assert_eq!(
        r.dereferences.values().copied().collect::<Vec<_>>(),
        [
            Maybe, NonNull, Null, NonNull, Null, NonNull, NonNull, NonNull, NonNull
        ],
        "{:?} {:?}",
        b.signature,
        b.instructions
    );
    let b = body(
        "void f(int *p) {int x=1; p=0; *p; p=NULL; p[1]; p=nullptr; *p; (p=&x, *p=2); if(x!=2) bad();}",
    );
    let r = analyze_null_diagnostics(&b, &Calls::new(), &Default::default());
    assert_eq!(
        r.dereferences.values().copied().collect::<Vec<_>>(),
        [Null, Null, Null, NonNull]
    );
    assert!(!r.reachable.contains(&call(&b, "bad")));
}

#[test]
fn heap_fields_aliases_and_indirect_writes() {
    let b = body(
        "struct S {int *f;}; void f(int **out){struct S s; struct S *p=&s; s.f=NULL; *p->f; int x; p->f=&x; *s.f; *out=&x; **out;}",
    );
    let r = analyze_null_diagnostics(&b, &Calls::new(), &Default::default());
    assert_eq!(
        r.dereferences.values().copied().collect::<Vec<_>>(),
        [
            NonNull, NonNull, Null, NonNull, NonNull, NonNull, Maybe, Maybe, NonNull
        ],
        "{:?}",
        b.instructions
    );
    assert!(
        r.summary
            .writes
            .iter()
            .any(|p| p.root == Target::Argument(0) && p.members == [Member::Field("*".into())])
    );
}

#[test]
fn positional_and_designated_members_use_their_declared_pointer_types() {
    let b = body(
        "struct Pair { int *z; int *a; }; union Slot { int *p; long i; };
        void f(void){ int x; struct Pair s={&x,0}; *s.z; *s.a; s.z=0; *s.z;
        union Slot u={.p=&x}; *u.p; u.p=0; *u.p; }",
    );
    let r = analyze_null_diagnostics(&b, &Calls::new(), &Default::default());
    let derefs: Vec<_> = r
        .dereferences
        .iter()
        .filter_map(|(id, value)| {
            let i = &b.instructions[id];
            if i.op != Op::Load {
                return None;
            }
            let lignin_sem::ssa::Definition::Instruction(addr) = b.definitions.get(&i.inputs[0])?
            else {
                return None;
            };
            matches!(&b.instructions[addr].op,Op::FieldAddr(name) if name=="*").then_some(*value)
        })
        .collect();
    assert_eq!(
        derefs,
        [NonNull, Null, Null, NonNull, Null],
        "{:?}",
        b.cfg.instructions
    );
}

#[test]
fn pointer_typedefs_keep_null_literals_and_callback_guards() {
    let b = body(
        "typedef int *Ptr; typedef int (*Callback)(int);
        void use(Callback fn){Ptr p=0; *p; if(fn) fn(1);}",
    );
    let r = analyze_null_diagnostics(&b, &Calls::new(), &Default::default());
    assert_eq!(
        r.dereferences.values().copied().collect::<Vec<_>>(),
        [Null, NonNull],
        "{:?} {:?}",
        b.signature,
        b.instructions
    );
}

#[test]
fn cleanup_labels_release_only_acquired_handles() {
    let b = body(
        "int work(int err){void *p=malloc(8); if(!p) return -1; FILE *f=fopen(\"a\",\"r\");
        if(!f) goto cleanup; if(err) goto close_file; use(f);
        close_file: fclose(f); cleanup: free(p); return err;}",
    );
    let r = b.analyze(&Calls::new());
    assert!(r.reachable.contains(&call(&b, "free")));
    assert!(r.obligations.is_empty(), "{:?}", r.obligations);
    assert!(
        !body("void f(){void *p=calloc(1,2);}")
            .analyze(&Calls::new())
            .obligations
            .is_empty()
    );
}

#[test]
fn switch_fallthrough_break_and_loop_targets() {
    let b = body(
        "void test(int k){int x; int *p=NULL; switch(k){
        case 0: p=&x; case 1: *p; break; default: p=&x; *p; }
        for(int i=0;i<k;i++){if(i==2)continue; if(i>4)break;}
        while(k--) { if(k)break; } do { k++; } while(k<2); }",
    );
    let r = analyze_null_diagnostics(&b, &Calls::new(), &Default::default());
    assert_eq!(
        r.dereferences.values().copied().collect::<Vec<_>>(),
        [Maybe, NonNull]
    );
    assert_eq!(
        b.cfg
            .branch_edges
            .iter()
            .filter(|e| e.kind == CfgBranchKind::Fallthrough)
            .count(),
        1
    );
    assert_eq!(
        b.cfg
            .branch_edges
            .iter()
            .filter(|e| e.kind == CfgBranchKind::LoopBack)
            .count(),
        3
    );
    assert!(!b.phis.is_empty());
}

#[test]
fn callbacks_invoke_the_function_pointer_parameter() {
    let b = body("int apply(int (*fn)(int),int x){return fn ? (*fn)(x) : 0;}");
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences.values().next(), Some(&NonNull));
    assert!(
        r.summary
            .invokes
            .iter()
            .any(|p| p.root == Target::Argument(0))
    );
}
