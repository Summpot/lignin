use lignin_base::{TextRange, TextSize};
use lignin_lang_agda::{
    AgdaLanguage, ast, ast::SyntaxKind, ast::static_token_text as text, parse_agda, parse_agda_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, LigninFileTree, SyntaxNode, TextEdit, TriviaKind};

// Exercise the workspace highlighter against the generated table without adding
// a dependency from the grammar to the highlighting crate.
#[rustfmt::skip]
#[path = "../../../crates/lignin-highlight/src/lib.rs"]
pub mod highlight;
use highlight::{HighlightSpan, Highlighter};
use lignin_std::highlight::HighlightKind;

fn valid(source: &str) -> LigninFileTree {
    let tree = parse_agda(source);
    assert_eq!(tree.live_root.text(text), source);
    assert!(
        tree.diagnostics.is_empty(),
        "{source:?} -> {:?}",
        tree.diagnostics
    );
    assert!(!tree.is_incomplete(), "{source:?}");
    tree
}

fn root(source: &str) -> ast::SourceFile {
    ast::SourceFile::cast(SyntaxNode::new_root(valid(source).live_root)).unwrap()
}

fn descendants<T: AstNode>(node: &impl AstNode) -> impl Iterator<Item = T> {
    let mut stack = vec![node.syntax().clone()];
    std::iter::from_fn(move || {
        while let Some(node) = stack.pop() {
            stack.extend(node.children(text).into_iter().rev());
            if let Some(found) = T::cast(node) {
                return Some(found);
            }
        }
        None
    })
}

fn fragments<T: AstNode>(node: &impl AstNode) -> Vec<String> {
    descendants::<T>(node)
        .map(|n| n.syntax().text(text).trim().to_owned())
        .collect()
}

#[test]
fn options_pragma_is_a_declaration_and_not_comment_trivia() {
    const OPTIONS: &str = "{-# OPTIONS --safe --without-K #-}";
    let source = format!("{OPTIONS}\nmodule Safe where\n");
    let tree = valid(&source);
    assert!(
        tree.live_root
            .arena
            .trivia
            .iter()
            .all(|t| t.kind() != TriviaKind::BlockComment as u8)
    );
    let file: ast::SourceFile = parse_agda_root(&source).unwrap();
    let mut decls = file.declarations();
    let ast::Decl::Pragma(pragma) = decls.next().unwrap().unwrap() else {
        panic!("missing OPTIONS declaration");
    };
    let token = pragma.text().unwrap();
    assert_eq!(token.kind(), SyntaxKind::PRAGMA as u16);
    assert_eq!(token.text(text), OPTIONS);
    assert!(matches!(decls.next(), Some(Ok(ast::Decl::ModuleDecl(_)))));
    assert!(decls.next().is_none());
}

#[test]
fn nested_comments_and_interaction_holes_keep_their_contents() {
    let comment = "{- outer\n {- inner -} tail -}";
    let interaction = "{! λ x → {! x !} !}";
    let source = format!("a = ?\n{comment}\nb = {interaction}\nc = ?12\n");
    let tree = valid(&source);
    let arena = &tree.live_root.arena;
    let comments: Vec<_> = arena
        .trivia
        .iter()
        .enumerate()
        .filter(|(_, t)| t.kind() == TriviaKind::BlockComment as u8)
        .map(|(i, _)| arena.trivia_str(i))
        .collect();
    assert_eq!(comments, [comment]);
    let file = ast::SourceFile::cast(SyntaxNode::new_root(tree.live_root)).unwrap();
    assert_eq!(file.declarations().len(), 3);
    let holes: Vec<_> = descendants::<ast::HoleExpr>(&file)
        .map(|h| h.hole().unwrap())
        .collect();
    assert_eq!(holes.len(), 3);
    for (hole, (kind, spelling)) in holes.iter().zip([
        (SyntaxKind::HOLE, "?"),
        (SyntaxKind::INTERACTION, interaction),
        (SyntaxKind::HOLE, "?12"),
    ]) {
        assert_eq!(hole.kind(), kind as u16);
        assert_eq!(hole.text(text), spelling);
    }
}

#[test]
fn dependent_types_and_lambdas_preserve_telescope_order() {
    let file = root(
        "id : ∀ {A : Set₁} (x : A) ⦃ i : A ⦄ {{ j : A }} → x ≡ x\nid = λ {A} x ⦃ i ⦄ {{ j }} → refl\n",
    );
    let forall = descendants::<ast::ForallExpr>(&file).next().unwrap();
    let params = forall.params().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(matches!(
        params.as_slice(),
        [
            ast::Binder::ImplicitBinder(_),
            ast::Binder::ExplicitBinder(_),
            ast::Binder::InstanceBinder(_),
            ast::Binder::InstanceBinder(_),
        ]
    ));
    assert_eq!(
        fragments::<ast::Binding>(&forall),
        ["A : Set₁", "x : A", "i : A", "j : A"]
    );
    assert_eq!(fragments::<ast::UniverseExpr>(&forall), ["Set₁"]);
    assert_eq!(
        fragments::<ast::NameExpr>(&forall.body().unwrap()),
        ["x", "≡", "x"]
    );
    let lambda = descendants::<ast::LambdaExpr>(&file).next().unwrap();
    assert_eq!(fragments::<ast::ParamName>(&lambda), ["A", "x", "i", "j"]);
    assert_eq!(fragments::<ast::NameExpr>(&lambda), ["refl"]);
}

#[test]
fn grouped_declarations_expose_each_name_and_notation_part() {
    let file = root("infixr 5 _∷_ _++_\nsyntax bind x f = x >>= f\nA B C : Set\n");
    let fixity = descendants::<ast::FixityDecl>(&file).next().unwrap();
    assert_eq!(fixity.names().len(), 2);
    let syntax = descendants::<ast::SyntaxDecl>(&file).next().unwrap();
    assert_eq!(fragments::<ast::NotationPart>(&syntax), ["x", ">>=", "f"]);
    let signature = descendants::<ast::TypeSignature>(&file).next().unwrap();
    assert_eq!(signature.name().unwrap().text(text), "A");
    assert_eq!(fragments::<ast::DeclName>(&signature), ["B", "C"]);
}

#[test]
fn typed_groups_start_right_associative_arrows() {
    let file = root("f : (x : ℕ) → {y : ℕ} → ⦃ i : T x ⦄ → {{ j : T y }} → ℕ\n");
    let mut ty = descendants::<ast::TypeSignature>(&file)
        .next()
        .unwrap()
        .field_type()
        .unwrap();
    for (kind, spelling) in [
        (SyntaxKind::ExplicitBinder, "(x : ℕ)"),
        (SyntaxKind::ImplicitBinder, "{y : ℕ}"),
        (SyntaxKind::InstanceBinder, "⦃ i : T x ⦄"),
        (SyntaxKind::InstanceBinder, "{{ j : T y }}"),
    ] {
        let ast::Expr::ArrowExpr(arrow) = ty else {
            panic!("expected arrow before {spelling}")
        };
        let binder = arrow.lhs().unwrap();
        assert_eq!(binder.syntax().kind(), kind as u16);
        assert_eq!(binder.syntax().text(text).trim(), spelling);
        assert_eq!(arrow.op().unwrap().text(text), "→");
        ty = arrow.rhs().unwrap();
    }
    assert_eq!(ty.syntax().text(text).trim(), "ℕ");
}

#[test]
fn hidden_and_instance_patterns_and_arguments_are_distinct() {
    let file = root("f {x = v} ⦃ i ⦄ {{ j }} y = g {x = v} ⦃ i ⦄ {{ j }} y\n");
    let clause = descendants::<ast::FunctionClause>(&file).next().unwrap();
    let patterns = clause
        .params()
        .unwrap()
        .items()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let [
        ast::Pattern::ImplicitPattern(implicit),
        ast::Pattern::InstancePattern(_),
        ast::Pattern::InstancePattern(_),
        ast::Pattern::NamePattern(_),
    ] = patterns.as_slice()
    else {
        panic!("expected an implicit, two instance and an explicit pattern");
    };
    assert_eq!(implicit.name().unwrap().text(text), "x");
    assert_eq!(implicit.items().len(), 1);
    let call = descendants::<ast::CallExpr>(&clause).next().unwrap();
    assert_eq!(call.lhs().unwrap().syntax().text(text).trim(), "g");
    let args = call
        .op()
        .unwrap()
        .args()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(matches!(
        args.as_slice(),
        [
            ast::Atom::ImplicitArg(_),
            ast::Atom::InstanceArg(_),
            ast::Atom::InstanceArg(_),
            ast::Atom::NameExpr(_),
        ]
    ));
    assert_eq!(fragments::<ast::Argument>(&call), ["x = v", "i", "j"]);
    let named = descendants::<ast::Argument>(&call).next().unwrap();
    assert_eq!(named.name().unwrap().text(text), "x");
    assert_eq!(named.value().unwrap().syntax().text(text).trim(), "v");
    assert_eq!(fragments::<ast::NameExpr>(&call), ["g", "v", "i", "j", "y"]);
}

#[test]
fn qualified_heads_keep_their_parameters_body_and_local_module() {
    let file =
        root("R.Sub.field₁ x = helper x module Helpers where\n  helper y = y\nmodule Next where\n");
    let mut declarations = file.declarations();
    let ast::Decl::FunctionClause(clause) = declarations.next().unwrap().unwrap() else {
        panic!("expected a qualified function clause");
    };
    assert_eq!(clause.params().unwrap().items().len(), 1);
    assert_eq!(
        fragments::<ast::CallExpr>(&clause.body().unwrap()),
        ["helper x"]
    );
    assert_eq!(
        clause.local().unwrap().name().unwrap().text(text),
        "Helpers"
    );
    assert!(matches!(
        declarations.next(),
        Some(Ok(ast::Decl::ModuleDecl(_)))
    ));
}

#[test]
fn file_module_imports_and_parameterized_submodules() {
    let file = root(
        "module Demo.Main where
open import Data.Nat as N public using (ℕ; zero) renaming (suc to next) hiding (_+_)
module Inner {A : Set} (x : A) where
  value = x
module Copy = Inner zero
open Copy using (value)
",
    );
    assert_eq!(file.declarations().len(), 1);
    let modules: Vec<_> = descendants::<ast::ModuleDecl>(&file).collect();
    assert_eq!(modules.len(), 3);
    assert_eq!(
        modules[0].name().unwrap().syntax().text(text).trim(),
        "Demo.Main"
    );
    assert_eq!(modules[1].params().len(), 2);
    assert_eq!(fragments::<ast::FunctionClause>(&modules[1]), ["value = x"]);
    assert_eq!(
        fragments::<ast::ModuleApplication>(&modules[2]),
        ["Inner zero"]
    );
    let import = descendants::<ast::ImportDecl>(&file).next().unwrap();
    assert_eq!(
        import.path().unwrap().syntax().text(text).trim(),
        "Data.Nat"
    );
    assert_eq!(import.alias().unwrap().name().unwrap().text(text), "N");
    let directives = import.directives().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(matches!(
        directives.as_slice(),
        [
            ast::ImportDirective::PublicDirective(_),
            ast::ImportDirective::UsingDirective(_),
            ast::ImportDirective::RenamingDirective(_),
            ast::ImportDirective::HidingDirective(_),
        ]
    ));
    assert_eq!(
        fragments::<ast::ImportName>(&import),
        ["ℕ", "zero", "suc", "next", "_+_"]
    );
    assert_eq!(
        fragments::<ast::OpenDecl>(&file),
        ["open Copy using (value)"]
    );
}

#[test]
fn data_record_and_postulate_bodies_end_on_dedent() {
    let file = root(
        "data ℕ : Set where
  zero : ℕ
  suc : ℕ → ℕ
record Pair (A : Set) : Set where
  constructor pair
  field
    fst : A
    snd : A
postulate
  P : ℕ → Set
  p : P zero
example = record { fst = zero; snd = suc zero }
",
    );
    assert_eq!(file.declarations().len(), 4);
    let data = descendants::<ast::DataDecl>(&file).next().unwrap();
    assert_eq!(data.name().unwrap().text(text), "ℕ");
    assert_eq!(
        fragments::<ast::TypeSignature>(&data.body().unwrap()),
        ["zero : ℕ", "suc : ℕ → ℕ"]
    );
    let record = descendants::<ast::RecordDecl>(&file).next().unwrap();
    assert_eq!(record.params().len(), 1);
    let body = record.body().unwrap();
    assert_eq!(
        fragments::<ast::ConstructorDecl>(&body),
        ["constructor pair"]
    );
    let fields = descendants::<ast::FieldDecl>(&body).next().unwrap();
    assert_eq!(
        fragments::<ast::TypeSignature>(&fields),
        ["fst : A", "snd : A"]
    );
    let postulate = descendants::<ast::PostulateDecl>(&file).next().unwrap();
    assert_eq!(
        fragments::<ast::TypeSignature>(&postulate),
        ["P : ℕ → Set", "p : P zero"]
    );
    assert_eq!(
        fragments::<ast::FieldAssignment>(&file),
        ["fst = zero;", "snd = suc zero"]
    );
}

#[test]
fn mutual_with_where_and_let_keep_local_declarations_nested() {
    let file = root(
        "mutual
  even zero = true
  even (suc n) = odd n
  odd n with even n
  ... | true = false
  ... | false = true
answer n = let x = even n in choose x
  where
    choose true = 1
    choose false = 0
",
    );
    assert_eq!(file.declarations().len(), 2);
    let mutual = descendants::<ast::MutualDecl>(&file).next().unwrap();
    assert_eq!(fragments::<ast::WithExpressions>(&mutual), ["with even n"]);
    assert_eq!(
        fragments::<ast::WithClause>(&mutual),
        ["... | true = false", "... | false = true"]
    );
    let local = descendants::<ast::WhereClause>(&file).next().unwrap();
    assert_eq!(
        fragments::<ast::FunctionClause>(&local),
        ["choose true = 1", "choose false = 0"]
    );
    let binding = descendants::<ast::LetExpr>(&file).next().unwrap();
    assert_eq!(
        fragments::<ast::FunctionClause>(&binding.bindings().unwrap()),
        ["x = even n"]
    );
    assert_eq!(
        binding.body().unwrap().syntax().text(text).trim(),
        "choose x"
    );
}

#[test]
fn empty_data_body_does_not_capture_following_declarations() {
    let file = root("data ⊥ : Set where\nabsurd : ⊥ → A\nabsurd ()\n");
    let decls = file.declarations().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(matches!(
        decls.as_slice(),
        [
            ast::Decl::DataDecl(_),
            ast::Decl::TypeSignature(_),
            ast::Decl::AbsurdClause(_)
        ]
    ));
    assert_eq!(fragments::<ast::AbsurdPattern>(&file), ["()"]);
}

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        "",
        "-- comment only\r\n",
        "module Empty where",
        "data Void : Set where",
        "record Empty : Set where\n",
        "id : forall {A : Set} -> A -> A\nid = \\ x -> x\n",
        "infixr 5 _∷_\nxs = 1 ∷ 2 ∷ []\n",
        "postulate { A : Set; x : A }\nf = let { y = x } in y\n",
        "f x = let\n  y = x\n  z = y\n in z\n",
        "choose = λ { true → 1; false → 0 }\n",
        "f = do\n  x ← action\n  pure x\n",
        "module Unicode where\r\n  x′ = \"λ\"\r\n  c = 'ℕ' -- eof",
    ] {
        valid(source);
    }
}

#[test]
fn every_utf8_prefix_round_trips_even_inside_delimiters() {
    let source = "{-# OPTIONS --safe --without-K #-}
module M (A : Set₁) where
{- outer {- inside -} -}
f : ∀ {x : A} → ⦃ y : A ⦄ → A
f {x} ⦃ y ⦄ = let s = \"λ\" in {! x !}
";
    valid(source);
    for (end, _) in source.char_indices() {
        let prefix = &source[..end];
        assert_eq!(
            parse_agda(prefix).live_root.text(text),
            prefix,
            "at byte {end}"
        );
    }
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in [
        "module M (A : Set",
        "id : ∀ {A : Set} →",
        "f x = let y = x in",
        "f = (λ x → x",
        "open import A using (x;",
        "bad = ⦃ i",
        "broken =\ngood x = x\n",
    ] {
        let tree = parse_agda(source);
        assert_eq!(tree.live_root.text(text), source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let source = "module M where\nf : ℕ → ℕ\nf x = suc x\ng = f 1\n";
    let before = valid(source);
    for (old, replacement) in [("suc x", "x"), ("1", "{! ℕ !}"), ("g =", "-- note\ng =")] {
        let at = source.find(old).unwrap();
        let edit = TextEdit {
            range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
            replacement: replacement.into(),
        };
        let changed = edit.apply(source);
        let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
        let actual = AgdaLanguage::parse_file(&changed, Some(&reuse));
        let fresh = valid(&changed);
        assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
        assert_eq!(actual.live_root.text(text), changed);
        assert_eq!(
            actual.live_root.arena.structural_digest,
            fresh.live_root.arena.structural_digest
        );
    }
}

#[test]
fn highlight_spans_follow_agda_tokens_and_declaration_roles() {
    use HighlightKind::*;
    let source = "{-# OPTIONS --safe --without-K #-}
module Demo.Main where
{- outer {- nested -} -}
open import Data.Nat as N renaming (suc to next)
data ℕ : Set where
  zero : ℕ
record Box (A : Set₁) : Set₁ where
  constructor box
  field value : A
apply : ∀ {A : Set} → A → A
apply x = id x
str = \"λ\"
n = 42 -- done";
    let tree = valid(source);
    assert!(std::ptr::eq(AgdaLanguage::HIGHLIGHT, &ast::HIGHLIGHT_TABLE));
    let spans = Highlighter::new::<AgdaLanguage>().highlight(&tree);
    let mut end = 0;
    let pieces: Vec<_> = spans
        .iter()
        .map(|span| {
            let start = span.range.start.to_usize();
            assert!(start >= end);
            end = span.range.end.to_usize();
            assert!(end > start);
            (&source[start..end], span.kind)
        })
        .collect();
    assert_eq!(
        pieces,
        [
            ("{-# OPTIONS --safe --without-K #-}", Attribute),
            ("module", Keyword),
            ("Demo", Namespace),
            (".", Punctuation),
            ("Main", Namespace),
            ("where", Keyword),
            ("{- outer {- nested -} -}", Comment),
            ("open", Keyword),
            ("import", Keyword),
            ("Data", Namespace),
            (".", Punctuation),
            ("Nat", Namespace),
            ("as", Keyword),
            ("N", Namespace),
            ("renaming", Keyword),
            ("(", Punctuation),
            ("suc", Variable),
            ("to", Keyword),
            ("next", Variable),
            (")", Punctuation),
            ("data", Keyword),
            ("ℕ", Type),
            (":", Punctuation),
            ("Set", Type),
            ("where", Keyword),
            ("zero", Function),
            (":", Punctuation),
            ("ℕ", Variable),
            ("record", Keyword),
            ("Box", Type),
            ("(", Punctuation),
            ("A", Parameter),
            (":", Punctuation),
            ("Set₁", Type),
            (")", Punctuation),
            (":", Punctuation),
            ("Set₁", Type),
            ("where", Keyword),
            ("constructor", Keyword),
            ("box", Function),
            ("field", Keyword),
            ("value", Property),
            (":", Punctuation),
            ("A", Variable),
            ("apply", Function),
            (":", Punctuation),
            ("∀", Keyword),
            ("{", Punctuation),
            ("A", Parameter),
            (":", Punctuation),
            ("Set", Type),
            ("}", Punctuation),
            ("→", Operator),
            ("A", Variable),
            ("→", Operator),
            ("A", Variable),
            ("apply", Function),
            ("x", Parameter),
            ("=", Operator),
            ("id", Function),
            ("x", Variable),
            ("str", Function),
            ("=", Operator),
            ("\"λ\"", String),
            ("n", Function),
            ("=", Operator),
            ("42", Number),
            ("-- done", Comment),
        ]
    );
}

#[cfg(feature = "ql")]
#[test]
fn query_and_rewrite_project_arguments_and_parameters() {
    use lignin_base::{BoundaryId, ConcurrentInterner, FileId};
    use lignin_ql::{
        BoundaryInternTable, DatalogEngine, FactProjector, RewriteContext, SessionAgnosticFactSink,
        SourceEncodingGuard, StaticQueryLanguage, active_predicate_names,
        build_rewrite_plan_from_engine, execute_rewrite_plan, load_slice_into_engine, parse_ligq,
        plan_active_predicates,
    };
    use lignin_sem::SemanticBuildCtx;
    use lignin_std::StaticSyntaxAdapter;
    use lignin_syntax::GreenSubtree;
    use std::sync::Arc;

    let source = "module Demo where\nf x = pick {A = ℕ} ⦃ i ⦄ {{ j }} x\ng = pick 0\n";
    let tree = valid(source);
    let program = parse_ligq(
        r#"
        (query (match ?fn (agda::FunctionClause name: "f" params: (?p)))
               (function_parameter ?fn 0 ?p) (token_text ?p "x")
               (emit-diagnostic :node ?fn))
        (query (match ?c (CallExpr callee: "pick" args: (?a ?b ?d ?v)))
               (call_argument ?c 0 ?ty) (token_text ?ty "ℕ")
               (call_argument ?c 1 ?i) (token_text ?i "i")
               (call_argument ?c 2 ?j) (token_text ?j "j")
               (call_argument ?c 3 ?v) (token_text ?v "x")
               (emit-diagnostic :node ?c))
        (rewrite pick-suc (when (match ?call (CallExpr callee: "pick" args: (?x))))
                          (replace ?call (agda-expr "suc $?x")))
    "#,
    )
    .unwrap();
    let ctx = SemanticBuildCtx {
        file_id: FileId(1),
        boundary_id: BoundaryId::ROOT,
        ast_ids: &tree.skeleton_ast_ids,
        interner: &ConcurrentInterner::new(),
    };
    let mut sink = SessionAgnosticFactSink::default();
    AgdaLanguage::fact_projector().project_boundary_facts(
        &ctx,
        &tree.live_root,
        &plan_active_predicates(&program),
        &mut sink,
    );
    let facts = sink.finalize();
    let mut engine = DatalogEngine::new();
    let mut ids = BoundaryInternTable::new();
    for (key, name) in active_predicate_names(&program) {
        if let Some(slice) = facts.get(&key) {
            load_slice_into_engine(
                &mut engine,
                &mut ids,
                ctx.file_id,
                ctx.boundary_id,
                &name,
                slice,
            );
        }
    }
    for query in &program.queries {
        engine.add_rule(query.rule.clone());
    }
    engine.add_rule(program.rewrites[0].when_rule.clone());
    engine.evaluate_all().unwrap();
    for query in &program.queries {
        assert_eq!(
            engine.relation_len(&query.rule.head.predicate),
            1,
            "{:?}",
            query.rule
        );
    }
    let syntax = Arc::new(StaticSyntaxAdapter::<AgdaLanguage>::default());
    let plan = build_rewrite_plan_from_engine(
        &program.rewrites,
        &engine,
        &ids,
        &|id| {
            let sub = GreenSubtree {
                arena: tree.live_root.arena.clone(),
                node: ctx.ast_ids.node_of(id.local)?,
            };
            Some(lignin_ql::rewrite::capture_text(&sub, &*syntax))
        },
        &|_| Some(syntax.clone()),
    )
    .unwrap();
    assert_eq!(plan.actions.len(), 1);
    let rewrite = RewriteContext {
        file_id: ctx.file_id,
        boundary_id: ctx.boundary_id,
        file_path: "Demo.agda",
        root: &tree.live_root,
        ast_ids: ctx.ast_ids,
        syntax: &*syntax,
        encoding: SourceEncodingGuard::Utf8,
        target_indent: None,
        slot_metas: Default::default(),
        node_bps: Default::default(),
        expansion_map: None,
        hygiene_verifier: None,
    };
    let result = execute_rewrite_plan(&rewrite, &plan).unwrap();
    assert_eq!(result.new_source, source.replace("pick 0", "suc 0"));
    valid(&result.new_source);
}

#[cfg(feature = "workspace")]
#[test]
fn import_cleanup_preserves_open_aliased_and_qualified_imports() {
    use lignin_db::{RootKind, VfsPath, Workspace};

    let source = "module Demo where
open import Data.Nat using (ℕ)
open import Data.Bool public
import Data.List as L
import Data.Maybe
import Unused
x : ℕ
x = 0
xs = L.[]
y = Data.Maybe.nothing
";
    valid(source);
    let mut workspace = Workspace::new();
    let language = workspace.register::<AgdaLanguage>().unwrap();
    let path = "Demo.agda";
    let file = workspace.add_file(VfsPath::new(path), RootKind::Workspace, language, source);
    let program = lignin_ql::parse_ligq(r#"(import "std/cleanup-unused-imports")"#).unwrap();
    let changes =
        lignin_db::rewrite::plan(&mut workspace, &[(file, path.into(), language)], &program)
            .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].file, file);
    assert_eq!(
        changes[0].text.as_ref(),
        source.replace("import Unused\n", "")
    );
    valid(&changes[0].text);
}
