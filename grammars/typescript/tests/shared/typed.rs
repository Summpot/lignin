use super::common::{bodies, receiver};
use lignin_sem::flow::Nullness::*;

#[test]
fn typed_parameters_and_assertions() {
    for (param, code, want) in [
        ("x:string|null", "x.use()", Maybe),
        ("x:Foo|undefined", "if(x!==undefined)x.use()", NonNull),
        ("x?:Foo", "if(typeof x !== 'undefined')x.use()", NonNull),
        ("x?:Foo|null", "if(x!==undefined)x.use()", Maybe),
        ("x:Foo|null", "if(x!==null)x.use()", NonNull),
        ("x:Foo", "x.use()", NonNull),
        ("x?:Foo", "x!.use()", NonNull),
        ("x:Foo|null", "(x as Foo).use()", Maybe),
        ("x?:Foo", "let y=x!;x.use()", Maybe),
    ] {
        let b = bodies(&format!("function f({param}){{{code}}}")).remove(0);
        assert_eq!(receiver(&b, "use"), want, "{param} {code}");
    }
}

#[test]
fn signatures_skip_overloads_and_keep_field_types() {
    let b = bodies(
        "function f(x: Foo): Foo; function f(x: Foo): Foo { return x; } class C { sure!: Foo; maybe?: Foo; static label='hi'; run(){this.sure.good();this.maybe.bad();} }",
    );
    assert_eq!(b.len(), 3);
    assert_eq!(b[0].signature.return_type, "Foo");
    assert_eq!(b[2].signature.fields["maybe"].ty, "Foo|undefined");
    assert!(b[2].signature.fields["label"].global);
    assert_eq!(receiver(&b[2], "good"), NonNull);
    assert_eq!(receiver(&b[2], "bad"), Maybe);
}

#[test]
fn typed_arrow_preserves_its_signature() {
    let b = bodies("const f=(x?: Foo): string => x?.use() ?? 'none';");
    assert_eq!(b[1].signature.parameters[0].ty, "Foo|undefined");
    assert_eq!(b[1].signature.return_type, "string");
    assert_eq!(receiver(&b[1], "use"), NonNull);
}
