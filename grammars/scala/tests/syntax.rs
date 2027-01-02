use lignin_lang_scala::{
    ScalaLanguage,
    ast::{self, SyntaxKind, static_token_text as text},
    parse_scala, parse_scala_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{LigninFileTree, SyntaxNode};

fn valid(source: &str) -> LigninFileTree {
    let tree = parse_scala(source);
    assert_eq!(tree.live_root.text(text), source);
    assert!(
        tree.diagnostics.is_empty(),
        "{source:?} -> {:?}",
        tree.diagnostics
    );
    assert!(!tree.is_incomplete(), "{source:?}");
    tree
}

fn count(tree: &LigninFileTree, kind: SyntaxKind) -> usize {
    let mut stack = vec![SyntaxNode::new_root(tree.live_root.clone())];
    let mut found = 0;
    while let Some(node) = stack.pop() {
        found += usize::from(node.kind() == kind as u16);
        stack.extend(node.children(text));
    }
    found
}

fn contains(source: &str, kinds: &[SyntaxKind]) {
    let tree = valid(source);
    for &kind in kinds {
        assert!(count(&tree, kind) > 0, "{source:?} lacks {kind:?}");
    }
}

#[test]
fn scala2_packages_templates_and_members() {
    use SyntaxKind::*;
    contains(
        r#"package example.tools
import scala.annotation.tailrec
import scala.collection.{mutable => m, immutable, _}

sealed trait Tree[+A]
final case class Leaf[A](value: A) extends Tree[A]
case object Empty extends Tree[Nothing]
object Tree {
  @tailrec
  private[tools] def size(xs: List[Int], n: Int = 0): Int =
    if (xs.isEmpty) n else size(xs.tail, n + 1)
  @deprecated("use size", "2.0")
  protected lazy val cached: Int = size(List(1, 2))
}
"#,
        &[
            PackageDecl,
            ImportDecl,
            Rename,
            TraitDecl,
            ClassDecl,
            ObjectDecl,
            Param,
            Annotation,
            DefDecl,
            IfExpr,
            ValDecl,
        ],
    );
    valid(
        "package a.b { package c { class Foo private (val n: Int) extends Base(n) with Serializable } }",
    );
    valid(
        "package object syntax { implicit class Ops(val x: Int) extends AnyVal { def doubled = x * 2 } }",
    );
}

#[test]
fn imports_and_exports() {
    use SyntaxKind::*;
    contains(
        "import a.b._\nimport c.*, d.{a, b as c, x => y, given, *}\nexport foo.{bar as baz, given Ordering[Int]}\n",
        &[ImportDecl, ExportDecl, Selectors, Rename, TypeArgs],
    );
    valid("import scala.math.Ordering.Implicits.given\nimport A.B as C\nexport C.*");
}

#[test]
fn scala3_enum_and_indentation() {
    use SyntaxKind::*;
    let tree = valid(
        "enum Color derives CanEqual:\n  case Red, Green, Blue\n  case RGB(r: Int, g: Int, b: Int)\n  def isRed = this == Red\nend Color\nval color = Color.Red\n",
    );
    assert_eq!(count(&tree, EnumVariant), 4);
    assert_eq!(count(&tree, EndMarker), 1);
    assert_eq!(count(&tree, DefDecl), 1);
    valid("enum Option[+T] { case Some(value: T); case None }");
    valid("enum Planet(val mass: Double) { case Earth extends Planet(5.97e24) }");
}

#[test]
fn scala3_givens_using_and_extensions() {
    use SyntaxKind::*;
    contains(
        r#"object Instances:
  given intOrder: Ordering[Int] with
    def compare(x: Int, y: Int): Int = x - y
  given [A](using ord: Ordering[A]): Ordering[List[A]] = make(ord)
  extension [A](xs: List[A])(using Ordering[A])
    def largest: A = xs.max
    def least: A = xs.min
  def sort[A](xs: List[A])(using ctx: Ordering[A]) = xs.sorted(using ctx)
end Instances
"#,
        &[
            GivenDecl,
            GivenHead,
            Using,
            ExtensionDecl,
            IndentedBlock,
            UnnamedParam,
            CallExpr,
        ],
    );
    valid("given Ordering[Int] = Ordering.Int");
    valid("given Ordering[String] with { def compare(a: String, b: String) = a.compareTo(b) }");
    valid("extension (n: Int) def square: Int = n * n");
}

#[test]
fn scala3_control_flow_and_end_markers() {
    use SyntaxKind::*;
    contains(
        r#"class Counter:
  private var i: Int = 0
  def run(n: Int): Int =
    while i < n do
      i += 1
    end while
    if i > 0 then
      val result = i
      result
    else
      0
    end if
  end run
end Counter
"#,
        &[
            ClassDecl,
            VarDecl,
            WhileExpr,
            AssignmentExpr,
            IfExpr,
            ElseClause,
            EndMarker,
        ],
    );
    valid("object A { def inc(x: Int) = if x > 0 then x + 1 else 0 }");
}

#[test]
fn type_parameters_and_modifiers() {
    use SyntaxKind::*;
    contains(
        "open class Box[A, +B <: Upper >: Lower : ContextBound](val value: B)\nopaque type Id = Long\ntransparent inline infix def plus[A: Numeric](a: A)(using ctx: Ctx) = a + a\n",
        &[SoftModifier, TypeDecl, TypeBound, ContextBound, ParamClause],
    );
    valid("abstract class A[-T] { protected def run(f: T => Unit): Unit; type Item <: T }");
    valid(
        "type Result[A] = Either[String, A] | Null\ntype Both = Left & Right\ntype F = [A] =>> Map[String, A]",
    );
    valid("implicit def convert[A](a: => A)(implicit ev: Show[A]): String = ev.show(a)");
    valid("erased def evidence[T](erased x: T): Unit = ()");
}

#[test]
fn interpolation_reenters_scala() {
    use SyntaxKind::*;
    let source = r#"val str = s"hi $x ${a + b}, $$"
val fstr = f"$n%04d"
val path = raw"C:\$name"
val quoted = s"""${render("x")} and
$y"""
val nested = s"outer ${s"inner $z"}"
"#;
    let tree = valid(source);
    assert_eq!(count(&tree, InterpolatedString), 6);
    assert_eq!(count(&tree, Interpolation), 8);
    assert_eq!(count(&tree, AddExpr), 1);
    assert_eq!(count(&tree, CallExpr), 1);
}

#[test]
fn comments_literals_and_escaped_names() {
    use SyntaxKind::*;
    let source = r#"/* doc /* two /* three */ two */ doc */
val `type` = 1_000L // line comment
val δ = 0xFF
val c = 'a'
val f = 1.5f
val s = """literal "quotes", $x
second line"""
def ++(other: Int) = `type` + other
"#;
    let tree = valid(source);
    assert_eq!(count(&tree, LiteralExpr), 5);
    let comments: Vec<_> = (ScalaLanguage::PARSER.raw_tokens)(source)
        .into_iter()
        .filter(|t| t.kind == BlockComment as u16)
        .map(|t| &source[t.range])
        .collect();
    assert_eq!(comments, ["/* doc /* two /* three */ two */ doc */"]);
    valid("val `class` = obj.`type`\r\nval smile = '\\u263a'\r\n");
}

#[test]
fn pattern_matching_and_partial_functions() {
    use SyntaxKind::*;
    contains(
        r#"xs match {
  case Some(n) if n > 0 => n
  case h :: t => h
  case x @ Foo(_, rest @ _*) => x
  case _: String | null => 0
  case _ => -1
}"#,
        &[
            MatchExpr,
            CaseClause,
            Extractor,
            PatternArgs,
            RelationalExpr,
            UnaryExpr,
        ],
    );
    contains(
        "xs.collect { case (k, v) if valid(k) => v }",
        &[PartialApplyExpr, CaseClause],
    );
    valid(
        "def describe(x: Any) = x match\n  case s: String => s\n  case _ =>\n    val fallback = \"?\"\n    fallback\nend describe",
    );
}

#[test]
fn comprehensions_and_loops() {
    use SyntaxKind::*;
    contains(
        "for { x <- xs; if p(x); y = f(x) } yield y",
        &[ForExpr, Generator, Filter],
    );
    valid("for (x <- xs; y <- ys if x < y) yield (x, y)");
    valid("for {\n  (k, v) <- pairs\n  if v > 0\n} yield k");
    valid("for\n  x <- xs\n  y <- ys\n  if x < y\nyield\n  x + y");
    valid("var n = 0; while (n < 10) { n += 1 }; do { n -= 1 } while (n > 0)");
}

#[test]
fn calls_lambdas_and_operators() {
    use SyntaxKind::*;
    contains(
        "val f = (a, b) => a + b * 2\nval ys = xs map (x => f[Int](x))\nval zs = 1 :: 2 :: Nil",
        &[
            LambdaExpr,
            InfixExpr,
            AddExpr,
            MulExpr,
            TypeApplyExpr,
            CallExpr,
            ConsExpr,
        ],
    );
    valid("val ys = xs.map { x => x + 1 }.filter(_ > 0)");
    valid("val result = xs.map:\n  x => x + 1\n");
    valid("val callback: (Int, Int) => Int = (a: Int, b: Int) => a + b");
    valid("val z = a +\n  b * c\nval l = data\n  .map(f)\n  .toList");
    valid(
        "ThisBuild / scalaVersion := \"3.4.0\"\nlibraryDependencies += \"org\" %% \"lib\" % \"1.0\"",
    );
}

#[test]
fn exceptions_and_returns() {
    use SyntaxKind::*;
    contains(
        r#"def read(x: Int): Int = {
  try {
    if (x < 0) throw new IllegalArgumentException("negative")
    return f(x)
  } catch { case e: Exception => -1 }
  finally { close() }
}"#,
        &[
            TryExpr,
            ThrowExpr,
            NewExpr,
            ReturnExpr,
            CatchClause,
            FinallyClause,
        ],
    );
    valid("try\n  work()\ncatch\n  case ex: Error => report(ex)\nfinally\n  close()\n");
}

#[test]
fn malformed_and_truncated_files_are_lossless() {
    for source in [
        "class { }",
        "object A { def f(x: Int) = ",
        "val x = 1 +",
        "val broken = (1, 2",
        "val x = \"oops",
        "enum Color:",
        "xs match { case Some(x) => x",
        "val x = s\"bad ${x + 1",
        "def foo( = ???",
    ] {
        let tree = parse_scala(source);
        assert_eq!(tree.live_root.text(text), source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
    }
}

#[test]
fn typed_root_and_curried_parameters() {
    let source = "def show[A](a: A)(using ctx: Show[A]): String = ctx.show(a)";
    valid(source);
    let root = parse_scala_root(source).unwrap();
    let ast::Stmt::Decl(ast::Decl::DefDecl(method)) = root.statements().next().unwrap().unwrap()
    else {
        panic!("def")
    };
    assert_eq!(method.name().unwrap().syntax().text(text).trim(), "show");
    assert_eq!(method.params().unwrap().clauses().len(), 2);
    assert!(method.body().is_some());
}

#[test]
fn language_metadata_and_highlighting() {
    use SyntaxKind::*;
    use lignin_std::highlight::{HighlightKind as Role, HighlightStep::*};
    assert_eq!(ScalaLanguage::EXTENSIONS, ["scala", "sc", "sbt"]);
    assert_eq!(ScalaLanguage::PARSER.name, "scala");
    let table = ScalaLanguage::HIGHLIGHT;
    for (kind, role) in [
        (KwGiven, Role::Keyword),
        (KwMatch, Role::Keyword),
        (KwTrue, Role::Boolean),
        (KwNull, Role::Null),
        (NUMBER, Role::Number),
        (TRIPLE, Role::String),
        (InterpText, Role::String),
        (IDENT, Role::Variable),
        (PLUS, Role::Operator),
        (LPAREN, Role::Punctuation),
    ] {
        assert_eq!(table.tokens[kind as usize], Some(role), "{kind:?}");
    }
    let tree = valid("class C { def f(i: Int) = obj.call(g(i)) }");
    for (kind, role) in [
        (ClassDecl, Role::Type),
        (DefDeclName, Role::Function),
        (Param, Role::Parameter),
        (MemberTailMember, Role::Method),
        (NameExpr, Role::Function),
    ] {
        assert!(count(&tree, kind) > 0);
        assert!(table.rules.iter().any(|rule| {
            rule.role == Some(role) && rule.token.is_none_or(|t| t == IDENT as u16)
                && matches!(rule.path.first(), Some(Node(k) | Field(k, ..)) if *k == kind as u16)
        }), "{kind:?}");
    }
}

#[test]
fn edits_inside_definitions_match_a_clean_parse() {
    use lignin_base::{TextRange, TextSize};
    use lignin_syntax::{BoundaryReuseCtx, TextEdit};
    for src in [
        "object X { def f(a: Int) = { a + 1 }; def g = f(2) }",
        "object X:\n  def f(a: Int) =\n    a + 1\n  def g = f(2)\nend X\n",
    ] {
        let before = valid(src);
        assert!(!before.boundaries.entries.is_empty());
        let offset = src.find('1').unwrap() as u32;
        let edit = TextEdit {
            range: TextRange::new(TextSize(offset), TextSize(offset + 1)),
            replacement: "100".into(),
        };
        let changed = edit.apply(src);
        let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
        let incremental = ScalaLanguage::parse_file(&changed, Some(&reuse));
        let fresh = valid(&changed);
        assert_eq!(incremental.live_root.text(text), changed);
        assert!(
            incremental.diagnostics.is_empty(),
            "{:?}",
            incremental.diagnostics
        );
        assert_eq!(
            incremental.live_root.arena.structural_digest,
            fresh.live_root.arena.structural_digest
        );
    }
}

#[test]
fn truncated_prefixes_keep_every_byte() {
    let source = "object Demo:\r\n  /* nested /* comment */ */\r\n  def print(π: Int) =\r\n    output(s\"value ${π + 1}\")\r\nend Demo\r\n";
    for (len, _) in source.char_indices() {
        let prefix = &source[..len];
        assert_eq!(parse_scala(prefix).live_root.text(text), prefix);
    }
}

#[cfg(feature = "ql")]
#[test]
fn expression_templates_preserve_precedence() {
    use lignin_ql::render_native_template;
    use lignin_std::{StaticSyntaxAdapter, TemplateSigil};
    let rendered = render_native_template(
        &StaticSyntaxAdapter::<ScalaLanguage>::default(),
        "$?x * 3",
        &TemplateSigil::default(),
        &std::collections::BTreeMap::from([("?x".into(), "a + b".into())]),
    )
    .unwrap();
    assert_eq!(rendered, "(a + b) * 3");
    valid(&rendered);
}

#[cfg(feature = "workspace")]
#[test]
fn query_and_rewrite_scala_calls() {
    use lignin_db::{DatalogSession, RootKind, VfsPath, Workspace, rewrite};
    let mut ws = Workspace::new();
    let lang = ws.register::<ScalaLanguage>().unwrap();
    let path = "Example.scala";
    let source = "def f(x: Int): Int = identity(x + 1)\n";
    let file = ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, source);
    let program = lignin_ql::parse_ligq(
        r#"
        (query (match ?n (CallExpr callee: "identity" args: (?x)))
               (emit-diagnostic :kind "redundant" :node ?n))
        (rewrite unwrap (when (match ?n (CallExpr callee: "identity" args: (?x))))
                 (replace ?n (scala-expr "$?x")))
    "#,
    )
    .unwrap();
    let session = DatalogSession::run_program(&ws.snapshot(), &program).unwrap();
    assert_eq!(
        session
            .engine
            .relation(&program.queries[0].rule.head.predicate)
            .len(),
        1
    );
    let changes = rewrite::plan(&mut ws, &[(file, path.into(), lang)], &program).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].text.as_ref(), "def f(x: Int): Int = x + 1\n");
    valid(&changes[0].text);
}
