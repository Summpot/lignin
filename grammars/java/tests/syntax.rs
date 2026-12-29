use lignin_lang_java::{ast, parse_java};

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        "record Pair<T>(T a,T b) implements Comparable<Pair<T>> { public int compareTo(Pair<T> that) {return 0;} }",
        "class X {int test(int x) {return x >>> 2 + 1; }}",
        "List<Map<String,List<Integer>>> x = new ArrayList<>();",
        "class Key { private final String s; Key(String s){this.s=s;} @Override public String toString(){return s;} }",
        "class Test { int x = a < b ? 0 : 1; void foo(){ if (x < b + c) return; } }",
        "a < b + c;",
        "for (int i =0; i < items.size(); ++i) { doIt(items.get(i)); }",
        "foo.bar.baz(x);",
        "List<String> s = xs.stream().filter(x -> x != null).toList();",
        "@Target({FOO, BAR}) @interface Marker {}",
        "class C { public <T> T get(T a) { return a; } }",
        "class Box<T> { <U> Box(U value) {} }",
        "List<String> xs = new java.util.ArrayList<>();",
        "class C { void m(String... args) {} }",
        "interface A {String name(); int value() default 1;}",
        "List<Integer> x = Stream.of(1).map(a -> a*2).toList();",
        "List<T> xs = (List<T>)value;",
        "try (var input = open()) { input.read(); } catch(IOException e) { throw new RuntimeException(e); }",
        "a = (a < b ? a : b);",
        "x = a >> b + c;",
        "var y = x instanceof Foo foo ? foo : null;",
        "Runnable r = () -> {};",
        "java.util.function.Function<Integer,Integer> f = (Integer a) -> a+1;",
        "String x = obj.<String>get();",
        "int[][] xs = {{1},{2,3}};",
        "class C { static final long WAIT = 1_000L; }",
        "class Demo { void run() {java.util.List<java.lang.String> a = new java.util.ArrayList<>();} }",
        "List<Integer> xs = new ArrayList<>();",
        "for (Map.Entry<String, Object> e : map.entrySet()) { e.getValue(); }",
        "Object x = (Outer.Inner<String>[]) array;",
        "class C { void f() {if (a < obj.x) doIt(); }}",
        "List<byte[]> bufs = new ArrayList<>();",
        "return (Comparator<Map.Entry<K, V>> & Serializable) (a,b) -> 0;",
        "@SuppressWarnings(value={\"type\", \"unchecked\"}) class Cache {}",
        "class Caf\u{00e9} { int \u{53d8}\u{91cf}; }",
        "class Ops { int x = a >>> b + c; }",
    ] {
        let tree = parse_java(source);
        assert!(
            tree.diagnostics.is_empty(),
            "{source:?} -> {:?}",
            tree.diagnostics
        );
        assert!(!tree.is_incomplete(), "{source:?}");
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn malformed_inputs_are_detected_without_losing_source() {
    for source in [
        "class { }",
        "class A { int x = ; }",
        "class A { void f( { }",
        "import ;",
        "class A { int x }",
        "class A {void f(int x int y) {}}",
        "foo(1 2);",
        "List<Thing x;",
        "class A{",
        "var y = ;",
        "int a = [1,2];",
        "String x = \"bad;",
        "if (a) { return ;",
        "int a = 1_ ;",
        "int n = 0x;",
        "class C { void f(int n,){}}",
        "class X {void f(){a + ;}}",
        "int x = ();",
        "a = 1 + ;",
        "package q",
        "x = 2",
        "class A { void f() {a..b();}}",
        "x = a ? 1 ;",
        "class B {void x(int) {} }",
        "int n = 123abc;",
        "int x = a > > 1;",
        "record R(int x) {",
    ] {
        let tree = parse_java(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn closing_type_arguments_do_not_merge_into_shifts() {
    use ast::SyntaxKind;
    let tree = parse_java("Map<K, List<V>> m; int x = a >> b; int y = a >>> b; boolean z = a > b;");
    assert!(tree.diagnostics.is_empty());
    assert!(!tree.is_incomplete());
    let count = |kind: SyntaxKind| {
        tree.live_root
            .arena
            .nodes
            .iter()
            .filter(|n| n.kind == kind as u16)
            .count()
    };
    assert_eq!(count(SyntaxKind::TypeArgs), 2);
    assert_eq!(count(SyntaxKind::RightShiftExpr), 1);
    assert_eq!(count(SyntaxKind::UnsignedShiftExpr), 1);
    assert_eq!(count(SyntaxKind::RelationalExpr), 1);
}

#[test]
fn recursive_type_prefixes_follow_the_whole_type() {
    use ast::SyntaxKind::*;
    let path = format!("{}Outer", "segment.".repeat(140));
    let ty = format!("{path}<Map<A, List<? extends B.C<D[]>>>>.Inner<E>[][]");
    for (source, expected) in [
        (format!("{ty} value;"), FieldDecl),
        ("int[][][].class.getName();".into(), ClassLiteral),
        (format!("Object v = ({ty}) other;"), CastExpr),
        (format!("for ({ty} v : values) visit(v);"), LocalDecl),
        (format!("Function f = ({ty} v) -> v;"), Param),
        (format!("Object f = {ty}::new;"), MethodReferenceType),
        (
            "class C { <A extends X<Y>, B> C(A a, B b) {} }".into(),
            GenericConstructor,
        ),
    ] {
        let tree = parse_java(&source);
        assert!(
            tree.diagnostics.is_empty(),
            "{expected:?}: {:?}",
            tree.diagnostics
        );
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
        assert!(
            tree.live_root
                .arena
                .nodes
                .iter()
                .any(|n| n.kind == expected as u16),
            "{expected:?}"
        );
    }
}

#[test]
fn incomplete_type_probes_leave_expressions_alone() {
    use ast::SyntaxKind::*;
    for source in [
        "a.b.c < x + y;",
        "x = (name) + y;",
        "x = (a.b) - b;",
        "for (x < y; i < j; i++) g();",
        "f((a < b) && c);",
    ] {
        let tree = parse_java(source);
        assert!(
            tree.diagnostics.is_empty(),
            "{source}: {:?}",
            tree.diagnostics
        );
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
        for kind in [CastExpr, LocalDecl, FieldDecl] {
            assert!(
                !tree
                    .live_root
                    .arena
                    .nodes
                    .iter()
                    .any(|n| n.kind == kind as u16),
                "{source}: {kind:?}"
            );
        }
    }
}

#[test]
fn case_patterns_and_yield_calls_follow_complete_subexpressions() {
    use ast::SyntaxKind::*;
    for (source, expected, excluded) in [
        (
            "switch (x) { case pkg.Outer<A<B>>.Inner<C> value -> f(value); default -> g(); }",
            Pattern,
            CaseExpr,
        ),
        (
            "switch (x) { case pkg.Pair<String, Integer>(String s, Integer i) -> f(s); default -> g(); }",
            Pattern,
            CaseExpr,
        ),
        (
            "switch (x) { case pkg.Kind.A when check() -> f(); default -> g(); }",
            CaseExpr,
            Pattern,
        ),
        (
            "switch (x) { case a < b -> f(); default -> g(); }",
            CaseExpr,
            Pattern,
        ),
        ("yield(x.y(z, 1), value);", ExprStmt, YieldStmt),
        ("yield(a.b(c, d));", YieldStmt, ExprStmt),
        ("yield(new Pair<A, B>(a, b));", YieldStmt, ExprStmt),
        ("yield(new int[] { a, b });", YieldStmt, ExprStmt),
    ] {
        let tree = parse_java(source);
        assert!(
            tree.diagnostics.is_empty(),
            "{source}: {:?}",
            tree.diagnostics
        );
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
        let has = |kind| {
            tree.live_root
                .arena
                .nodes
                .iter()
                .any(|n| n.kind == kind as u16)
        };
        assert!(has(expected), "{source}: missing {expected:?}");
        assert!(!has(excluded), "{source}: unexpected {excluded:?}");
    }
}
