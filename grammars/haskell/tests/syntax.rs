use lignin_base::{TextRange, TextSize};
use lignin_lang_haskell::{
    HaskellLanguage, ast, ast::SyntaxKind as K, ast::static_token_text as text, parse_haskell,
    parse_haskell_root,
};
use lignin_std::{AstNode, RawSyntaxKind, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, LigninFileTree, SyntaxNode, TextEdit};

// Exercise the workspace highlighter without adding it to the frontend's dependencies.
#[rustfmt::skip]
#[path = "../../../crates/lignin-highlight/src/lib.rs"]
pub mod lignin_highlight;
use lignin_highlight::{HighlightKind, HighlightSpan, Highlighter};

fn valid_tree(source: &str) -> LigninFileTree {
    let tree = parse_haskell(source);
    assert_eq!(tree.live_root.text(text), source);
    assert!(
        tree.diagnostics.is_empty(),
        "{source}\n{:#?}",
        tree.diagnostics
    );
    assert!(!tree.is_incomplete(), "{source}");
    tree
}

fn valid(source: &str) -> SyntaxNode {
    SyntaxNode::new_root(valid_tree(source).live_root)
}

fn nodes(root: &SyntaxNode, kind: K) -> Vec<SyntaxNode> {
    let mut found = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(node) = stack.pop() {
        if node.kind() == kind as u16 {
            found.push(node.clone());
        }
        stack.extend(node.children(text).into_iter().rev());
    }
    found
}

fn assert_kinds(source: &str, kinds: &[K]) -> SyntaxNode {
    let root = valid(source);
    for kind in kinds {
        assert!(
            !nodes(&root, *kind).is_empty(),
            "{kind:?} missing in {source}"
        );
    }
    root
}

fn lex(source: &str) -> Vec<(K, &str)> {
    (HaskellLanguage::PARSER.raw_tokens)(source)
        .into_iter()
        .map(|t| (K::from_raw(t.kind), &source[t.range]))
        .filter(|(k, _)| !matches!(k, K::WS | K::PhysNl))
        .collect()
}

#[test]
fn module_exports_imports_and_pragmas() {
    use lignin_std::traits::{CallExpr, FunctionDecl, ImportDecl, SymbolDecl};
    let source = r#"{-# LANGUAGE GADTs, TypeApplications #-}
{-# OPTIONS_GHC -Wall #-}
module Foo.Bar (a, B(..), module C, (<+>), T(A, B),) where
import qualified Data.Map.Strict as M (Map, lookup)
import C hiding (foo, T(..))
import {-# SOURCE #-} safe "pkg" Data.Set qualified as Set
{-# INLINE a #-}
a key m = M.lookup key m
"#;
    let tree = valid(source);
    let imports = nodes(&tree, K::ImportDecl);
    assert_eq!(imports.len(), 3);
    let first = ast::ImportDecl::cast(imports[0].clone()).unwrap();
    assert_eq!(first.module_path().unwrap(), "Data.Map.Strict");
    assert_eq!(
        first
            .alias()
            .unwrap()
            .name()
            .unwrap()
            .syntax()
            .text(text)
            .trim(),
        "M"
    );
    assert_eq!(
        first.items().unwrap().syntax().text(text).trim(),
        "(Map, lookup)"
    );
    assert_eq!(nodes(&tree, K::Pragma).len(), 4);
    let root = parse_haskell_root(source).unwrap();
    assert_eq!(root.pragmas().len(), 2);
    assert_eq!(
        root.header()
            .unwrap()
            .name()
            .unwrap()
            .syntax()
            .text(text)
            .trim(),
        "Foo.Bar"
    );
    assert_eq!(HaskellLanguage::EXTENSIONS, ["hs", "hs-boot", "hsc"]);
    let ast::TopDecl::Decl(ast::Decl::FunctionDecl(f)) =
        root.declarations().last().unwrap().unwrap()
    else {
        panic!("expected a function")
    };
    assert_eq!(f.name_text().unwrap(), "a");
    assert_eq!(f.params().unwrap().items().len(), 2);
    assert_eq!(f.param_nodes().len(), 2);
    assert_eq!(
        f.body().unwrap().syntax().text(text).trim(),
        "= M.lookup key m"
    );
    let call = ast::CallExpr::cast(nodes(&tree, K::CallExpr).pop().unwrap()).unwrap();
    assert_eq!(call.callee_node().unwrap().text(text).trim(), "M.lookup");
    assert_eq!(call.arg_nodes().len(), 2);
}

#[test]
fn signatures_type_synonyms_and_type_families() {
    assert_kinds(
        r#"f, g :: (Eq a, Show b) => a -> b -> IO ()
type Pair a b = (a, b)
data family Container a
type family Result (a :: Type) :: Type where
  Result Int = Bool
  Result [a] = Maybe a
type instance Elem (Maybe a) = a
type Flags = '[ 'True, 'False ]
run :: forall a. (Ord a, Read a) => [a] -> Maybe a
run = head @a
"#,
        &[
            K::TypeSignature,
            K::TypeDecl,
            K::DataFamilyDecl,
            K::TypeFamilyDecl,
            K::TypeEquation,
            K::TypeInstanceDecl,
            K::PromotedType,
            K::Forall,
            K::TypeApplyExpr,
        ],
    );
}

#[test]
fn algebraic_data_records_and_gadts() {
    assert_kinds(
        r#"data Choice a b = L a | R b deriving (Eq, Show)
data Rec = Rec { a, b :: !Int, label :: String } deriving stock (Show)
newtype Id a = Id { unId :: a } deriving newtype (Eq, Ord)
data Expr a where
  Lit :: Int -> Expr Int
  Add :: Expr Int -> Expr Int -> Expr Int
  Pair :: Expr a -> Expr b -> Expr (a, b)
data Box a where { Box :: { unBox :: a } -> Box a }
deriving instance Show a => Show (Box a)
"#,
        &[
            K::DataDecl,
            K::NewtypeDecl,
            K::FieldDecl,
            K::StrictType,
            K::LayoutConstructors,
            K::GadtConstructor,
            K::BracedConstructors,
            K::DerivingDecl,
        ],
    );
}

#[test]
fn classes_instances_and_associated_types() {
    assert_kinds(
        r#"class (Eq a, Show a) => Render a b | a -> b where
  type Output a
  render :: a -> b
  render x = show x
instance Render Int String where
  type Output Int = String
  render n = show n
instance Eq a => Eq (Box a) where { Box x == Box y = x == y }
"#,
        &[
            K::ClassDecl,
            K::Dependency,
            K::InstanceDecl,
            K::TypeDecl,
            K::TypeSignature,
            K::LayoutDecls,
            K::BracedDecls,
        ],
    );
}

#[test]
fn fixities_ffi_and_defaults() {
    assert_kinds(
        r#"infixl 6 <+>, <*>
infixr 5 :*:
infix 4 `elem`
(<+>) :: Int -> Int -> Int
x <+> y = x + y
foreign import ccall unsafe "math.h sin" c_sin :: Double -> Double
foreign export ccall "hs_double" double :: Int -> Int
default (Integer, Double)
"#,
        &[
            K::FixityDecl,
            K::OperatorName,
            K::InfixBinding,
            K::ForeignDecl,
            K::DefaultDecl,
        ],
    );
}

const LAYOUT: &str = r#"main = do
  x <- getLine
  let y = read x
  case y of
    Just n -> do
      print n
      pure ()
    Nothing -> pure ()
  putStrLn "done"
answer = 42
"#;

#[test]
fn nested_do_and_case_close_at_the_right_scope() {
    let tree = valid(LAYOUT);
    let blocks = nodes(&tree, K::LayoutStatements);
    assert_eq!(blocks.len(), 2);
    assert!(blocks[0].text(text).trim().ends_with("\"done\""));
    assert!(blocks[1].text(text).trim().ends_with("pure ()"));
    assert_eq!(nodes(&tree, K::BindStmt).len(), 1);
    assert_eq!(nodes(&tree, K::LetStmt).len(), 1);
    assert_eq!(nodes(&tree, K::Alternative).len(), 2);
    assert_eq!(parse_haskell_root(LAYOUT).unwrap().declarations().len(), 2);
}

#[test]
fn where_guards_and_let_bindings() {
    assert_kinds(
        r#"choose x
  | Just y <- x, even y = double y
  | otherwise = 0
  where
    double n = n * k
    k = 2
result = let
  x = 1
  y = 2
 in x + y
result' = let x = 1
              y = x + 1
          in y
again n = local n where local x = x
"#,
        &[
            K::GuardedRhs,
            K::WhereClause,
            K::LayoutDecls,
            K::InlineLet,
            K::LetExpr,
            K::BindStmt,
        ],
    );
}

#[test]
fn where_clauses_follow_both_simple_and_guarded_rhs() {
    for (rhs, expected) in [
        ("= g x", K::EquationRhs),
        ("| x > 0 = g x", K::GuardedEquations),
    ] {
        let source = format!("f x {rhs} where g y = y\n");
        let root = valid(&source);
        let body = ast::BindingBody::cast(nodes(&root, K::BindingBody)[0].clone()).unwrap();
        assert_eq!(body.rhs().unwrap().syntax().kind(), expected as u16);
        assert_eq!(
            body.locals().unwrap().syntax().text(text).trim(),
            "where g y = y"
        );
    }
    for rhs in ["-> g x", "| x > 0 -> g x"] {
        let source = format!("f n = case n of Just x {rhs} where g y = y\n");
        let root = valid(&source);
        let alt = ast::Alternative::cast(nodes(&root, K::Alternative)[0].clone()).unwrap();
        assert_eq!(alt.rhs().unwrap().syntax().text(text).trim(), rhs);
        assert_eq!(
            alt.locals().unwrap().syntax().text(text).trim(),
            "where g y = y"
        );
    }
}

#[test]
fn braced_blocks_and_semicolons() {
    assert_kinds(
        r#"module App where {
  import M;
  f x = case x of { Just a -> a; Nothing -> 0; };
  g = let { a = 1; b = 2 } in a + b;
  main = do { x <- getLine; let y = length x; print y };
  h n = inc n where { inc x = x + 1 }
}
"#,
        &[
            K::BracedDecls,
            K::BracedAlternatives,
            K::BracedStatements,
            K::LetExpr,
            K::LetStmt,
        ],
    );
}

#[test]
fn lambdas_and_branches() {
    assert_kinds(
        r#"pair = \x y -> (x, y)
check x = if x < 0 then -x else x
sign n = if | n > 0 -> 1
            | n < 0 -> -1
            | otherwise -> 0
pick = \case
  Just a | a > 0 -> a
  _ -> 0
single x = case x of True -> 1; False -> 0
"#,
        &[
            K::LambdaExpr,
            K::LambdaCaseExpr,
            K::IfExpr,
            K::MultiWayIfExpr,
            K::GuardedAlternative,
            K::InlineAlternatives,
        ],
    );
}

#[test]
fn lists_ranges_and_comprehensions() {
    assert_kinds(
        r#"items = [1, 2, 3]
indices = [1..10]
odds = [1,3..]
values xs = [x | x <- xs, even x]
pairs xs ys = [(x,y) | x <- xs, y <- ys, let z = x + y, z > 1]
empty = []
"#,
        &[
            K::RangeTail,
            K::TupleTail,
            K::Comprehension,
            K::Qualifiers,
            K::LetStmt,
        ],
    );
}

#[test]
fn patterns_construction_and_update() {
    let root = assert_kinds(
        r#"make = Rec { a = 1, b = 2 }
update r = r { a = 2 }
pick whole@Rec{a = Just x, ..} = (x, whole)
first (x:_) = x
first [] = error "empty"
strict !x ~(y, z) = x + y
(a, b) = (1, 2)
Just found = lookup key table
"#,
        &[
            K::RecordExpr,
            K::RecordPattern,
            K::FieldPattern,
            K::AsPattern,
            K::StrictPattern,
            K::LazyPattern,
            K::PatternBinding,
        ],
    );
    let fields = nodes(&root, K::FieldValue);
    assert_eq!(fields.len(), 3);
    let field = ast::FieldValue::cast(fields[0].clone()).unwrap();
    assert_eq!(field.name().unwrap().text(text), "a");
    assert_eq!(field.value().unwrap().syntax().text(text).trim(), "1");
}

#[test]
fn sections_qualified_names_and_operators() {
    assert_kinds(
        r#"inc = (+ 1)
plus = (1 +)
present a xs = a `elem` xs
get k m = Data.Map.lookup k m
readInt = read @Int
chain = getLine >>= print . length
build = (:) <$> x <*> xs
joined = 1 : xs ++ ys
apply f x = f $ g x
"#,
        &[
            K::RightSection,
            K::LeftSection,
            K::NamedInfixExpr,
            K::TypeApplyExpr,
            K::ComposeExpr,
            K::BindExpr,
            K::ApplicativeExpr,
            K::ConsExpr,
            K::DollarExpr,
        ],
    );
}

#[test]
fn nested_comments_and_dash_operators() {
    let comment = "{- outer {- middle {- inner -} -} end -}";
    let source =
        format!("{comment}\nx = a --> b -- comment\ny = a <-- b --- docs\nz = a ---+ b\n--\n");
    valid(&source);
    let tokens = lex(&source);
    assert_eq!(tokens[0], (K::BlockComment, comment));
    for op in ["-->", "<--", "---+"] {
        assert!(tokens.contains(&(K::OP, op)));
    }
    assert_eq!(
        tokens.iter().filter(|(k, _)| *k == K::LineComment).count(),
        3
    );
    valid("f x = x {- one\n {- two -} -} + 1\r\n-- line\r\ng = 2\r\n");
}

#[test]
fn chars_ticks_numbers_and_string_gaps() {
    assert_eq!(
        lex("x' 'a' '\\n' 'Just"),
        [
            (K::IDENT, "x'"),
            (K::CHAR, "'a'"),
            (K::CHAR, "'\\n'"),
            (K::TICK, "'"),
            (K::CONID, "Just")
        ]
    );
    let source = r#"x' = 'a'
str = "word\n\"second\
      \part"
nums = (0xFF, 0o77, 0b1010, 1_000, 2.5e-2, 0x1.fp3)
π ∷ Double
π = 3.14
"#;
    valid(source);
    let tokens = lex(source);
    assert_eq!(tokens.iter().filter(|(k, _)| *k == K::STRING).count(), 1);
    assert_eq!(tokens.iter().filter(|(k, _)| *k == K::NUMBER).count(), 7);
}

fn highlights(source: &str) -> Vec<(&str, HighlightKind)> {
    let tree = valid_tree(source);
    let mut end = 0;
    Highlighter::new::<HaskellLanguage>()
        .highlight(&tree)
        .into_iter()
        .map(|HighlightSpan { range, kind }| {
            let start = range.start.to_usize();
            assert!(start >= end && start < range.end.to_usize());
            end = range.end.to_usize();
            (&source[start..end], kind)
        })
        .collect()
}

#[test]
fn highlights_declaration_and_control_keywords() {
    let source = r#"newtype N = N Int
class C a
instance C N
default (Int)
infix 4 ==
infixl 6 +
infixr 5 :
f x = let y = x in if y then True else False
g x = case x of _ -> x
h = mdo { pure () }
i = M.do { pure () }
"#;
    let keywords = highlights(source)
        .into_iter()
        .filter_map(|(s, k)| (k == HighlightKind::Keyword).then_some(s))
        .collect::<Vec<_>>();
    assert_eq!(
        keywords,
        [
            "newtype", "class", "instance", "default", "infix", "infixl", "infixr", "let", "in",
            "if", "then", "else", "case", "of", "mdo", "M.do"
        ]
    );
}

#[test]
fn highlights_distinguish_names_by_syntax() {
    use HighlightKind::*;
    let spans = highlights(
        r#"{-# LANGUAGE PatternSynonyms #-}
module Demo.Main (run, pattern On, module Extras) where
import safe qualified Data.List as L hiding (map, pattern)
type family Result a
data R = R { flag :: Bool } deriving stock (Show) deriving (Eq) via R
pattern On = True
foreign import ccall unsafe "c_fun" cfun :: Int -> Int
run :: forall t. t -> R -> R
run x' rec@R { flag = ok } = rec { flag = f x' `elem` L.map g xs }
next M.R { M.flag = _ } = M.R { M.flag = x `L.elem` xs }
keep = L.map
readInt = read @Int
readBool = P.read @Bool
"#,
    );
    let pieces = |kind| {
        spans
            .iter()
            .filter_map(|&(s, k)| (k == kind).then_some(s))
            .collect::<Vec<_>>()
    };
    assert_eq!(pieces(Namespace), ["Demo.Main", "Extras", "Data.List", "L"]);
    assert_eq!(
        pieces(Keyword),
        [
            "{-# LANGUAGE PatternSynonyms #-}",
            "module",
            "pattern",
            "module",
            "where",
            "import",
            "safe",
            "qualified",
            "as",
            "hiding",
            "type",
            "family",
            "data",
            "deriving",
            "stock",
            "deriving",
            "via",
            "pattern",
            "foreign",
            "import",
            "ccall",
            "unsafe",
            "forall",
        ]
    );
    assert_eq!(
        pieces(Function),
        [
            "cfun", "run", "run", "f", "elem", "L.map", "next", "L.elem", "keep", "readInt",
            "read", "readBool", "P.read"
        ]
    );
    assert_eq!(pieces(Parameter), ["a", "t", "x'", "rec", "ok"]);
    assert_eq!(
        pieces(Property),
        ["flag", "flag", "flag", "M.flag", "M.flag"]
    );
    assert_eq!(
        pieces(Type),
        [
            "On", "Result", "R", "R", "Bool", "Show", "Eq", "R", "On", "Int", "Int", "R", "R", "R",
            "M.R", "M.R", "Int", "Bool"
        ]
    );
    assert_eq!(
        pieces(Variable),
        [
            "run", "map", "pattern", "t", "rec", "x'", "g", "xs", "_", "x", "xs", "L.map"
        ]
    );
}

#[test]
fn highlights_literals_operators_punctuation_and_comment_trivia() {
    use HighlightKind::*;
    let source = r#"#!/usr/bin/env runhaskell
type T = 'False
x' = do { f [("字", 'λ', 2.5)]; a --> b `orElse` True }
{- outer {- nested -} -}
-- EOF"#;
    assert_eq!(
        highlights(source),
        [
            ("#!/usr/bin/env runhaskell", Comment),
            ("type", Keyword),
            ("T", Type),
            ("=", Operator),
            ("'", Punctuation),
            ("False", Boolean),
            ("x'", Function),
            ("=", Operator),
            ("do", Keyword),
            ("{", Punctuation),
            ("f", Function),
            ("[", Punctuation),
            ("(", Punctuation),
            ("\"字\"", String),
            (",", Punctuation),
            ("'λ'", String),
            (",", Punctuation),
            ("2.5", Number),
            (")", Punctuation),
            ("]", Punctuation),
            (";", Punctuation),
            ("a", Variable),
            ("-->", Operator),
            ("b", Variable),
            ("`", Punctuation),
            ("orElse", Function),
            ("`", Punctuation),
            ("True", Boolean),
            ("}", Punctuation),
            ("{- outer {- nested -} -}", Comment),
            ("-- EOF", Comment),
        ]
    );
}

#[test]
fn malformed_sources_are_diagnosed_and_lossless() {
    for source in [
        "{-# LANGUAGE GADTs",
        "module Bad (x, where",
        "import qualified Foo as",
        "f :: a ->",
        "x =",
        "x = (1 +",
        "xs = [1,2",
        "main = do\n  x <-",
        "f x = case x of\n  Just a ->",
        "a = \"unfinished",
        "ch = 'λ",
        "x = 1 {- nested {- x -}",
        "data Expr a where\n  A ::",
    ] {
        let tree = parse_haskell(source);
        assert_eq!(tree.live_root.text(text), source);
        assert!(
            !tree.diagnostics.is_empty(),
            "expected an error for {source:?}"
        );
    }
}

#[test]
fn every_utf8_prefix_round_trips() {
    for source in [
        LAYOUT,
        "module M (x) where\nx = let { y = 'λ' } in [y | True]\n",
        "{-# LANGUAGE GADTs #-}\n{- outer {- inside -} -}\nf x' = \"字\"\n",
        "module Foo where\r\nimport qualified Data.List as L (map)\r\nf a | a > 0 = g a where g b = b\r\n",
        "data Expr a where\n  Lit :: Int -> Expr Int\nf r@R{label = x} = r { label = x }\n",
        "x <+> y = case x of { Just a -> a --> y; _ -> '🌲' } -- EOF",
    ] {
        valid(source);
        for end in source.char_indices().map(|(i, _)| i).chain([source.len()]) {
            let prefix = &source[..end];
            assert_eq!(parse_haskell(prefix).live_root.text(text), prefix);
        }
    }
}

#[test]
fn incremental_edit_matches_fresh_tree() {
    let before = parse_haskell(LAYOUT);
    let at = LAYOUT.find("print n").unwrap() as u32;
    let edit = TextEdit {
        range: TextRange::new(TextSize(at), TextSize(at + 7)),
        replacement: "print (n + 1)".to_owned(),
    };
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let source = edit.apply(LAYOUT);
    let actual = HaskellLanguage::parse_file(&source, Some(&reuse));
    let fresh = parse_haskell(&source);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), source);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}

#[cfg(feature = "sem")]
#[test]
fn module_exports_and_do_bindings_use_haskell_names() {
    use lignin_base::{BoundaryId, ConcurrentInterner, FileId};
    use lignin_sem::{
        EntityKind, Namespace, SemanticBuildCtx, SemanticDriver, StaticSemanticLanguage,
        TableDrivenSemanticDriver,
    };
    use lignin_std::{OwnedSemFactTables, TokenText};

    let tree = valid_tree(
        "module Main where\nimport M\ndata Box = Box Int\nmain = do\n  x' <- readLn\n  print x'\n",
    );
    let driver = TableDrivenSemanticDriver::new(
        OwnedSemFactTables::from_static(HaskellLanguage::SEM_TABLES, "").into(),
        HaskellLanguage::SCOPE,
        TokenText::Static(text),
    );
    let interner = ConcurrentInterner::new();
    let ctx = SemanticBuildCtx {
        file_id: FileId(1),
        boundary_id: BoundaryId::ROOT,
        ast_ids: &tree.skeleton_ast_ids,
        interner: &interner,
    };
    let interface = driver.extract_module_interface(&ctx, &tree.erased_skeleton);
    for (name, ns, kind) in [
        ("Main", Namespace::Package, EntityKind::Module),
        ("Box", Namespace::Type, EntityKind::Type),
        ("Box", Namespace::Value, EntityKind::Value),
        ("main", Namespace::Value, EntityKind::Value),
    ] {
        assert!(
            interface
                .exports
                .iter()
                .any(
                    |&(symbol, namespace, entity, _)| symbol == interner.intern(name)
                        && namespace == ns
                        && entity == kind
                ),
            "{name} in {ns:?}"
        );
    }
    assert_eq!(interface.imports[0].0.specifier.as_ref(), "M");
    let body = &tree.boundaries.entries[0];
    let ctx = SemanticBuildCtx {
        boundary_id: body.id,
        ast_ids: &body.ast_ids,
        ..ctx
    };
    let scope = driver.build_body_scope_graph(&ctx, &body.subtree);
    assert_eq!(scope.calls.len(), 1);
    let write = scope.writes.values().next().unwrap();
    assert_eq!(write.name, interner.intern("x'"));
    assert_eq!(write.rhs, "readLn");
}

#[cfg(feature = "sem")]
#[test]
fn cfg_keeps_calls_in_different_branches_independent() {
    use lignin_sem::{BodyCfg, StaticSemanticLanguage};
    let kinds = HaskellLanguage::cfg_kinds();
    for source in [
        "f x = if x then yes x else no x",
        "f x = case x of\n  Just y -> yes y\n  _ -> no x",
        "f x = case x of { Just y -> yes y; _ -> no x }",
        "f x = case x of Just y -> yes y; _ -> no x",
        "f = \\case { Just y -> yes y; x -> no x }",
        "f x | x > 0 = yes x\n    | otherwise = no x",
        "f x = if | x > 0 -> yes x\n         | otherwise -> no x",
        "f x = case x of y | y > 0 -> yes y\n                  | otherwise -> no y",
    ] {
        let tree = valid_tree(source);
        let body = &tree.boundaries.entries[0];
        let cfg = BodyCfg::build_from_green(body.id, &body.subtree, &body.ast_ids, &kinds);
        let calls = cfg
            .node_to_local
            .iter()
            .filter_map(|(&id, &local)| {
                let node = body.ast_ids.node_of(local)?;
                (body.subtree.arena.nodes[node.0 as usize].kind == K::CallExpr as u16).then_some(id)
            })
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 2, "{source}");
        assert!(
            !cfg.dominates(calls[0], calls[1]) && !cfg.dominates(calls[1], calls[0]),
            "{source}"
        );
    }
}

#[cfg(feature = "ql")]
#[test]
fn ql_queries_and_rewrites_a_call_in_a_do_block() {
    use lignin_base::{ConcurrentInterner, FileId};
    use lignin_ql::{
        BoundaryInternTable, DatalogEngine, FactProjector, RewriteContext, SessionAgnosticFactSink,
        SourceEncodingGuard, StaticQueryLanguage, active_predicate_names,
        build_rewrite_plan_from_engine, execute_rewrite_plan, load_slice_into_engine, parse_ligq,
        plan_active_predicates, rewrite::capture_text,
    };
    use lignin_sem::SemanticBuildCtx;
    use lignin_std::StaticSyntaxAdapter;
    use lignin_syntax::GreenSubtree;
    use std::sync::Arc;

    let source = "main = do\n  log 0\n  print (add 1 2) -- keep\n";
    let tree = valid_tree(source);
    let body = &tree.boundaries.entries[0];
    let program = parse_ligq(
        r#"
        (query
          (match ?do (haskell::DoExpr body: ((haskell::ExprStmt) (haskell::ExprStmt))))
          (match ?call (CallExpr callee: "add" args:
            ((haskell::CallArgument value: ?x) (haskell::CallArgument value: ?y))))
          (match ?call (haskell::CallExpr lhs: (IdentifierRef name: "add")))
          (call_argument ?call 0 ?x)
          (call_argument ?call 1 ?y)
          (match ?y (Literal value: "2"))
          (emit-diagnostic :kind "addition" :node ?call))
        (rewrite infix-add
          (when (match ?call (CallExpr callee: "add" args: (?x ?y))))
          (replace ?call (haskell-expr "$?x + $?y")))
    "#,
    )
    .unwrap();
    let ctx = SemanticBuildCtx {
        file_id: FileId(1),
        boundary_id: body.id,
        ast_ids: &body.ast_ids,
        interner: &ConcurrentInterner::new(),
    };
    let mut sink = SessionAgnosticFactSink::default();
    HaskellLanguage::fact_projector().project_boundary_facts(
        &ctx,
        &body.subtree,
        &plan_active_predicates(&program),
        &mut sink,
    );
    let facts = sink.finalize();
    let mut interns = BoundaryInternTable::new();
    let mut engine = DatalogEngine::new();
    for (key, name) in active_predicate_names(&program) {
        if let Some(slice) = facts.get(&key) {
            load_slice_into_engine(
                &mut engine,
                &mut interns,
                ctx.file_id,
                body.id,
                &name,
                slice,
            );
        }
    }
    let query = &program.queries[0].rule;
    engine.add_rule(query.clone());
    engine.add_rule(program.rewrites[0].when_rule.clone());
    engine.evaluate_all().unwrap();
    assert_eq!(engine.relation_len(&query.head.predicate), 1);

    let syntax = Arc::new(StaticSyntaxAdapter::<HaskellLanguage>::default());
    let plan = build_rewrite_plan_from_engine(
        &program.rewrites,
        &engine,
        &interns,
        &|id| {
            let sub = GreenSubtree {
                arena: body.subtree.arena.clone(),
                node: body.ast_ids.node_of(id.local)?,
            };
            Some(capture_text(&sub, &*syntax))
        },
        &|_| Some(syntax.clone()),
    )
    .unwrap();
    assert_eq!(plan.actions.len(), 1);
    let rewrite = RewriteContext {
        file_id: ctx.file_id,
        boundary_id: body.id,
        file_path: "Main.hs",
        root: &body.subtree,
        ast_ids: &body.ast_ids,
        syntax: &*syntax,
        encoding: SourceEncodingGuard::Utf8,
        target_indent: None,
        slot_metas: Default::default(),
        node_bps: Default::default(),
        expansion_map: None,
        hygiene_verifier: None,
    };
    let result = execute_rewrite_plan(&rewrite, &plan).unwrap();
    let rewritten = TextEdit {
        range: body.lex_range,
        replacement: result.new_source,
    }
    .apply(source);
    assert_eq!(rewritten, "main = do\n  log 0\n  print (1 + 2) -- keep\n");
    valid(&rewritten);
}

#[cfg(feature = "ql")]
#[test]
fn native_rewrite_fragments_preserve_syntax_and_precedence() {
    use lignin_base::RuleId;
    use lignin_std::{StaticSyntaxAdapter, TemplateSigil};

    for (kind, source) in [
        (K::Decl, "f x = x"),
        (K::Stmt, "x <- readLn"),
        (K::Type, "Maybe a -> [a]"),
        (K::Pattern, "Just x"),
        (K::Alternative, "Just x -> x"),
        (K::FieldValue, "label = name"),
    ] {
        assert!(
            HaskellLanguage::REWRITE_SYNTAX
                .entries
                .contains(&(kind as u16))
        );
        let parsed =
            (HaskellLanguage::PARSER.parse_template_fragment)(RuleId(kind as u16), source, None)
                .unwrap();
        assert_eq!(parsed.root.text(text), source);
        assert!(
            !parsed.root.header().has_error() && !parsed.root.header().is_incomplete(),
            "{kind:?}"
        );
    }
    let syntax = StaticSyntaxAdapter::<HaskellLanguage>::default();
    let render = |template| {
        lignin_ql::render_native_template(
            &syntax,
            template,
            &TemplateSigil::default(),
            &[("?x".into(), "a + b".into())].into(),
        )
    };
    assert_eq!(render("$?x * 2").unwrap(), "(a + b) * 2");
    assert_eq!(render("print $?x").unwrap(), "print (a + b)");
    assert!(render("$?x * (").is_err());
}

#[cfg(feature = "workspace")]
#[test]
fn ql_matches_layout_and_braced_blocks_with_the_same_list_patterns() {
    use lignin_db::{DatalogSession, RootKind, VfsPath, Workspace};
    use lignin_ql::parse_ligq;

    let source = r#"import qualified Actions as A (readValue)
readOne = do
  x <- A.readValue
  pure x
readTwo = do { ; x <- A.readValue;; pure x; }
getOne x = case x of
  Just n -> n
  _ -> 0
getTwo x = case x of { Just n -> n; _ -> 0 }
sumOne = let
  a = 1
  b = 2
 in a + b
sumTwo = let { a = 1; b = 2 } in a + b
"#;
    valid(source);
    let mut ws = Workspace::new();
    let lang = ws.register::<HaskellLanguage>().unwrap();
    ws.add_file(VfsPath::new("Blocks.hs"), RootKind::Workspace, lang, source);
    let program = parse_ligq(r#"
        (query
          (match ?import (ImportDecl path: "Actions"))
          (match ?import (haskell::ImportDecl alias: (haskell::ImportAlias name: "A")
                                              items: (haskell::ExportList)))
          (emit-diagnostic :kind "import" :node ?import))
        (query
          (match ?do (haskell::DoExpr body: ((haskell::BindStmt) (haskell::ExprStmt))))
          (emit-diagnostic :kind "do" :node ?do))
        (query
          (match ?case (Branch cases: ((haskell::Alternative) (haskell::Alternative))))
          (emit-diagnostic :kind "case" :node ?case))
        (query
          (match ?let (haskell::LetExpr declarations: ((FunctionDecl name: "a") (FunctionDecl name: "b"))))
          (emit-diagnostic :kind "let" :node ?let))
    "#).unwrap();
    let session = DatalogSession::run_program(&ws.snapshot(), &program).unwrap();
    for (q, expected) in program.queries.iter().zip([1, 2, 2, 2]) {
        assert_eq!(
            session.engine.relation_len(&q.rule.head.predicate),
            expected,
            "{}",
            q.emit.kind
        );
    }
}

#[cfg(feature = "workspace")]
#[test]
fn workspace_ql_resolves_names_and_rewrites_across_function_boundaries() {
    use lignin_db::{DatalogSession, RootKind, VfsPath, Workspace};
    use lignin_ql::parse_ligq;

    let mut ws = Workspace::new();
    let lang = ws.register::<HaskellLanguage>().unwrap();
    let source =
        "module Box where\ndata Box = Box Int\nwrap x' = Box x'\nrun a b = wrap a :: Box\n";
    valid(source);
    let path = "Box.hs";
    let file = ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, source);
    let program = parse_ligq(
        r#"
        (query
          (match ?fn (FunctionDecl name: "run" params: (?a ?b) body: (Block)))
          (function_parameter ?fn 0 ?a)
          (function_parameter ?fn 1 ?b)
          (match ?a (ParamDecl name: "a"))
          (match ?call (CallExpr callee: ?ref))
          (call_argument ?call 0 ?arg)
          (resolves_to ?arg ?a)
          (resolves_to ?ref ?wrap)
          (match ?wrap (FunctionDecl name: "wrap"))
          (emit-diagnostic :kind "bound-call" :node ?call))
        (query
          (match ?type (haskell::TypeName name: "Box"))
          (resolves_to ?type ?decl)
          (match ?decl (TypeDecl name: "Box"))
          (emit-diagnostic :kind "type" :node ?type))
        (query
          (match ?ctor (haskell::ConstructorExpr name: "Box"))
          (resolves_to ?ctor ?decl)
          (match ?decl (SymbolDecl name: "Box"))
          (emit-diagnostic :kind "constructor" :node ?ctor))
        (rewrite rename
          (when (match ?decl (FunctionDecl name: ?name))
                (token_text ?name "wrap")
                (match ?use (IdentifierRef name: "wrap"))
                (resolves_to ?use ?decl))
          (replace ?name "pack")
          (replace ?use "pack"))
    "#,
    )
    .unwrap();
    let session = DatalogSession::run_program(&ws.snapshot(), &program).unwrap();
    for q in &program.queries {
        assert_eq!(
            session.engine.relation_len(&q.rule.head.predicate),
            1,
            "{:?}",
            q.emit
        );
    }
    let changes =
        lignin_db::rewrite::plan(&mut ws, &[(file, path.into(), lang)], &program).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].text.as_ref(), source.replace("wrap", "pack"));
    valid(&changes[0].text);
}
