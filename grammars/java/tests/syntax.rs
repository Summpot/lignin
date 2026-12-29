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
