use lignin_lang_ocaml::{
    OcamlLanguage, ast, ast::static_token_text as text, parse_ocaml, parse_ocaml_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};

fn valid(source: &str) {
    let tree = parse_ocaml(source);
    assert_eq!(tree.live_root.text(text), source);
    assert!(
        tree.diagnostics.is_empty(),
        "{source:?} -> {:?}",
        tree.diagnostics
    );
    assert!(!tree.is_incomplete(), "{source:?}");
}

fn expression(source: &str) -> ast::Expr {
    valid(source);
    let root = parse_ocaml_root(source).unwrap();
    let mut items = root.items();
    let ast::Item::EvalItem(item) = items.next().unwrap().unwrap() else {
        panic!("expected evaluation item");
    };
    assert!(items.next().is_none());
    item.value().unwrap()
}

#[test]
fn implementations_and_interfaces_share_the_file_root() {
    assert_eq!(OcamlLanguage::EXTENSIONS, ["ml", "mli"]);
    for source in [
        "",
        "   \r\n",
        ";;",
        "#use \"config.ml\";;",
        "#!/usr/bin/env ocaml\nlet () = print_endline \"done\";;\n",
        "open! Stdlib\ninclude M\nlet answer = 42\nlet result = answer + 1\n",
        "let rec even n = n = 0 || odd (n - 1)\nand odd n = n <> 0 && even (n - 1)",
        "type +'a t\nval empty : 'a t\nval add : 'a -> 'a t -> 'a t\nexception Empty",
        "val ( >>= ) : 'a t -> ('a -> 'b t) -> 'b t",
        "external unsafe_get : 'a array -> int -> 'a = \"%array_unsafe_get\"",
        "external sqrt : float -> float = \"caml_sqrt_float\" \"sqrt\" [@@unboxed] [@@noalloc]",
        "exception Error of { file : string; line : int }\nexception E = M.Error",
    ] {
        valid(source);
    }
}

#[test]
fn typed_roots_expose_implementation_and_interface_items() {
    let implementation = "type t = int\nlet succ x = x + 1\n";
    let interface = "type t\nval succ : t -> t\n";
    for (source, is_interface) in [(implementation, false), (interface, true)] {
        valid(source);
        let root: ast::SourceFile = parse_ocaml_root(source).unwrap();
        assert_eq!(root.syntax().text(text), source);
        let mut items = root.items();
        let ast::Item::TypeItem(ty) = items.next().unwrap().unwrap() else {
            panic!("expected type declaration");
        };
        let ty = ty.first().unwrap();
        assert_eq!(ty.name().unwrap().text(text), "t");
        assert_eq!(ty.value().is_none(), is_interface);
        match items.next().unwrap().unwrap() {
            ast::Item::ValItem(val) if is_interface => {
                assert_eq!(val.name().unwrap().syntax().text(text).trim(), "succ");
                assert_eq!(
                    val.field_type().unwrap().syntax().text(text).trim(),
                    "t -> t"
                );
            }
            ast::Item::LetItem(item) if !is_interface => {
                let ast::Binding::FunctionBinding(f) = item.bindings().unwrap().first().unwrap()
                else {
                    panic!("expected function binding");
                };
                assert_eq!(f.name().unwrap().syntax().text(text).trim(), "succ");
                assert_eq!(f.params().unwrap().items().len(), 1);
                assert_eq!(f.body().unwrap().syntax().text(text).trim(), "x + 1");
            }
            other => panic!("unexpected item {other:?}"),
        }
        assert!(items.next().is_none());
    }
}

#[test]
fn repeated_bindings_keep_attributes_and_primitive_names() {
    let source = r#"type key = int and [@doc] value = string
external sqrt : float -> float = "caml_sqrt_float" "sqrt""#;
    valid(source);
    let root = parse_ocaml_root(source).unwrap();
    let mut items = root.items();
    let ast::Item::TypeItem(types) = items.next().unwrap().unwrap() else {
        panic!("expected type group");
    };
    let second = types.rest().next().unwrap().unwrap();
    assert_eq!(second.attributes().len(), 1);
    assert_eq!(
        second.binding().unwrap().name().unwrap().text(text),
        "value"
    );
    let ast::Item::ExternalItem(ext) = items.next().unwrap().unwrap() else {
        panic!("expected external");
    };
    let names = ext
        .primitives()
        .map(|name| name.unwrap().syntax().text(text).trim().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(names, [r#""caml_sqrt_float""#, r#""sqrt""#]);
}

#[test]
fn nested_comments_are_trivia_between_tokens() {
    use ast::SyntaxKind::*;
    let source = "let(* outer (* middle (* inner *) *) *)x'(* a *)(** b *)=(* \"*)\" *)7\n";
    valid(source);
    let kinds: Vec<_> = (OcamlLanguage::PARSER.raw_tokens)(source)
        .into_iter()
        .map(|t| t.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            KwLet,
            BlockComment,
            IDENT,
            BlockComment,
            BlockComment,
            EQUAL,
            BlockComment,
            INTEGER,
            NEWLINE
        ]
        .map(|kind| kind as u16)
    );
    let deep = format!("{} text {}", "(*".repeat(32), "*)".repeat(32));
    valid(&format!("{deep} let id x = x"));
    valid(&format!("let {deep} id x = {deep} x"));
    valid("(** Test [x * (n + 1)] and (** docs *) and '*' *)\n");
}

#[test]
fn literals_inside_nested_comments_do_not_change_depth() {
    use ast::SyntaxKind::BlockComment;
    for comment in [
        r#"(* '"' and '*' and '(' and ')' *)"#,
        r#"(* nested (* "escaped \" *) still in string" *) end *)"#,
        r#"(* {| *) (* |} and (* {|*)|} *) *)"#,
        r#"(* don't count 'a or x' as characters *)"#,
    ] {
        let tokens = (OcamlLanguage::PARSER.raw_tokens)(comment);
        assert_eq!(tokens.len(), 1, "{comment}");
        assert_eq!(tokens[0].kind, BlockComment as u16);
        assert_eq!(tokens[0].range, 0..comment.len());
        valid(&format!("let id x = M.{comment}id x"));
    }
}

#[test]
fn apostrophes_distinguish_chars_type_variables_and_primes() {
    use ast::SyntaxKind::*;
    let source = r#"type 'a box = Box of 'a
let x' = 'a'
let y'' = ('\n', '\'', '\\', '\123', '\x2a', '\o052')
let f (x' : 'a box) = x'"#;
    valid(source);
    let tokens = (OcamlLanguage::PARSER.raw_tokens)(source);
    let spellings = |kind| {
        tokens
            .iter()
            .filter(|t| t.kind == kind as u16)
            .map(|t| &source[t.range.clone()])
            .collect::<Vec<_>>()
    };
    assert_eq!(spellings(TypeVar), ["'a", "'a", "'a"]);
    assert_eq!(
        spellings(CHAR),
        [
            "'a'", r"'\n'", r"'\''", r"'\\'", r"'\123'", r"'\x2a'", r"'\o052'"
        ]
    );
    assert!(spellings(IDENT).contains(&"x'"));
    assert!(spellings(IDENT).contains(&"y''"));
}

#[test]
fn literal_delimiters_and_numeric_bases() {
    for source in [
        r#"let s = "one \"two\" \\ three\n""#,
        "let s = \"first\\\n  second\"",
        "let x = {||}",
        "let s = {|\" (* text *)\nraw |not_the_end} x |}",
        "let q = {sql_tag|select '|other}', '|}', '|sql}'\n(* raw *)|sql_tag}",
        "let quotes = [{a|x|a}; {b| |a} |b}; {|\\|}]",
        "let n = 0xCA_FE, 0o7_77, 0b10_01, 42L, 123l, 10n, 123_456",
        "let f = 2., 1_000.0, 3.14e-2, 1E+3, 0x1.fp+2, -.0.5",
    ] {
        valid(source);
    }
}

#[test]
fn type_equations_records_variants_and_gadts() {
    for source in [
        "type 'a tree = Leaf | Node of 'a * 'a tree * 'a tree",
        "type nonrec ('a, 'b) result = ('a, 'b) Stdlib.result = Ok of 'a | Error of 'b",
        "type t = private { mutable next : t option; f : 'a. 'a -> 'a; } and u = t list",
        "type _ expr = Int : int -> int expr | Pair : 'a expr * 'b expr -> ('a * 'b) expr",
        "type _ witness = | W : 'a. { x : 'a; y : 'a } -> 'a witness",
        "type t = ..\ntype t += A of string | B\ntype t += C = Other.C",
        "type 'a wrapped = 'a list constraint 'a = int",
        "type t = [ `Red | `RGB of int * int * int | `Other of string ]",
        "val use : [< `A | `B of string > `A ] -> [> `Done ]",
        "type point = < get : int; set : int -> unit >",
        "type readable = (module Readable with type t = string)",
        "val map : ?limit:int -> f:('a -> 'b) -> 'a list -> 'b list",
    ] {
        valid(source);
    }
}

#[test]
fn built_in_constructors_in_type_representations() {
    for source in [
        "type 'a chain = 'a list = [] | (::) of 'a * 'a chain",
        "type 'a chain = 'a list = | [] | ( :: ) of 'a * 'a chain\nval nil : 'a chain",
        "type flag = bool = false | true\ntype singleton = unit = ()",
    ] {
        valid(source);
    }
}

#[test]
fn modules_signatures_and_functors() {
    for source in [
        "module type S = sig type t val x : t end\nmodule M : S = struct type t = int let x = 1 end",
        "module Make (X : S) (Y : S) : S with type t = X.t = struct include X let y = Y.x end",
        "module F = functor (M : S) -> struct let x = M.x end\nmodule A = F(X)",
        "module type T = functor (X : S) -> S with type t = X.t and module M = X.M",
        "module type F = functor (S) -> T",
        "module type U = module type of List\ninclude U with type 'a t := 'a list",
        "module rec A : S = struct let f () = B.g () end and B : S = struct let g () = A.f () end",
        "module M : sig val f : 'a -> 'a end\nmodule N : S -> T",
        "module A = (B : S)\nmodule B = (val packed : S)\nlet packed = (module M : S)",
        "let f x = let module M = F (X) in let open M in run x",
        "let f x = let exception Stop in if x then raise Stop else ()",
    ] {
        valid(source);
    }
}

#[test]
fn functor_parameters_preserve_names_and_module_types() {
    let source = "module Make (X : S) (_ : T) () = struct include X end";
    valid(source);
    let root = parse_ocaml_root(source).unwrap();
    let ast::Item::ModuleItem(item) = root.items().next().unwrap().unwrap() else {
        panic!("expected functor binding");
    };
    let mut params = item.first().unwrap().params();
    for (name, ty) in [("X", "S"), ("_", "T")] {
        let param = params.next().unwrap().unwrap();
        assert_eq!(param.binding().unwrap().name().unwrap().text(text), name);
        assert_eq!(param.field_type().unwrap().syntax().text(text).trim(), ty);
    }
    let unit = params.next().unwrap().unwrap();
    assert!(unit.binding().is_none() && unit.field_type().is_none());
    assert!(params.next().is_none());
}

#[test]
fn patterns_guards_and_local_types() {
    for source in [
        "let rec length = function [] -> 0 | _ :: xs -> 1 + length xs",
        "let f = fun (Some x) ~y () -> x + y",
        "let f x = match x with | Some (a, b) when a > b -> a | Some (_, b) -> b | None -> 0",
        "let eval : type a. a expr -> a = function Int n -> n | Bool b -> b",
        "let get (type a) (x : a option) = match x with Some x -> x | None -> assert false",
        "let f = function ('a' .. 'z' | 'A' .. 'Z') as c -> Some c | _ -> None",
        "let f = function { M.x = Some x; y; _ } -> x + y | _ -> 0",
        "let f = function [|x; y|] -> x | [||] -> 0 | _ -> -1",
        "let run f = match f () with | exception Failure msg -> msg | result -> result",
        "let f = function `A x -> x | `B -> 0",
        "let first (x, _) = x\nlet (a, b) = 1, 2\nlet h :: t = xs",
        "let f = function Some _ | None as x -> x",
        "let f = function A -> .",
        "try f () with Not_found -> false | Failure s -> failwith s",
    ] {
        valid(source);
    }
}

#[test]
fn aliases_before_and_after_a_tuple_comma_bind_differently() {
    use ast::Pattern::{AliasPattern, TuplePattern};

    let source = "function Some _ as left, _ -> left | _, _ as pair -> fst pair";
    let ast::Expr::FunctionExpr(function) = expression(source) else {
        panic!("expected function");
    };
    let cases = function.cases().unwrap();
    let ast::MatchCasePattern::Pattern(TuplePattern(tuple)) =
        cases.first().unwrap().pattern().unwrap()
    else {
        panic!("expected a tuple with an aliased component");
    };
    let AliasPattern(alias) = tuple.lhs().unwrap() else {
        panic!("expected an alias on the left");
    };
    assert_eq!(alias.op().unwrap().name().unwrap().text(text), "left");
    let second = cases.rest().next().unwrap().unwrap();
    let ast::MatchCasePattern::Pattern(AliasPattern(alias)) = second.pattern().unwrap() else {
        panic!("expected an alias on the entire tuple");
    };
    assert_eq!(alias.op().unwrap().name().unwrap().text(text), "pair");
    assert!(matches!(alias.lhs().unwrap(), TuplePattern(_)));
}

#[test]
fn loops_conditionals_and_sequence_boundaries() {
    for source in [
        "let f b = if b then begin first (); second () end else third ()",
        "let () = for i = 0 to n - 1 do a.(i) <- i done",
        "let () = for i = n downto 0 do print_int i; print_newline () done",
        "let loop r = while !r > 0 do r := !r - 1; done",
        "let x = [if a then b else c; d; (e; f);]",
        "let xs = [|1; 2; 3;|] and ys = []",
        "let r = { a = 1; b }\nlet r' = { r with a = 2; b = f r.b }",
        "let f x = let a = g x and b = h x in a + b",
        "let w = lazy (f ())\nlet () = assert (Lazy.force w)",
    ] {
        valid(source);
    }
}

#[test]
fn application_labels_paths_and_binding_operators() {
    for source in [
        "let f ~x ?y ?(scale = 2) () = x * scale\nlet a = f ~x:3 ?y ~scale:n ()",
        "let f ~label:x ?default:(d = 1) y = x + d + y",
        "let f ~(x : int) ?(y : int = 0) () = x + y",
        "let s = String.sub s 0 n\nlet y = Mod.Sub.x + Mod.(x + y)",
        "let x = M.[a; b]\nlet y = M.{a; b}\nlet z = M.( + ) a b",
        "let use a r s i = a.(i) <- r.f; s.[i], r.M.field, a.{i, i}",
        "let ( let* ) x f = bind x f\nlet ( and+ ) a b = both a b",
        "let compute () = let* x = read () and* y = read () in let+ z = check x in (y, z)",
        "let pair a b = let+ x = a and+ y = b in x, y",
        "let ( ++ ) x y = x + y\nlet ( !% ) x = x\nlet v = !%x ++ f y",
    ] {
        valid(source);
    }
}

#[test]
fn binding_operators_keep_record_puns_and_quoted_values_separate() {
    let source = "let* r = load () and* id = read () in
                  let+ name = lookup id in
                  { r with name; note = {msg|keep |} and |other} here|msg} }";
    let ast::Expr::LetOpExpr(bind) = expression(source) else {
        panic!("expected binding operator");
    };
    assert_eq!(bind.op().unwrap().text(text), "let*");
    let mut rest = bind.rest();
    let second = rest.next().unwrap().unwrap();
    assert_eq!(second.pattern().unwrap().syntax().text(text).trim(), "id");
    assert!(rest.next().is_none());
    let ast::Expr::LetOpExpr(map) = bind.body().unwrap() else {
        panic!("expected a nested binding operator");
    };
    assert_eq!(map.op().unwrap().text(text), "let+");
    let ast::Expr::RecordExpr(update) = map.body().unwrap() else {
        panic!("expected record update");
    };
    let base = update.base().unwrap().value().unwrap();
    assert_eq!(base.syntax().text(text).trim(), "r");
    let mut fields = update.fields();
    let pun = fields.next().unwrap().unwrap();
    assert_eq!(pun.path().unwrap().name().unwrap().text(text), "name");
    assert!(pun.value().is_none());
    let note = fields.next().unwrap().unwrap();
    let Some(ast::Expr::QuotedString(value)) = note.value() else {
        panic!("expected a tagged string");
    };
    assert_eq!(
        value.syntax().text(text).trim(),
        "{msg|keep |} and |other} here|msg}"
    );
    assert!(fields.next().is_none());
    let ast::Expr::RecordExpr(literal) = expression("{ name; note = {||} }") else {
        panic!("expected record literal");
    };
    assert!(literal.base().is_none());
    assert_eq!(literal.fields().len(), 2);
}

#[test]
fn classes_objects_and_methods() {
    for source in [
        "class counter n = object (self) val mutable x = n method get = x method incr = x <- x + 1 method reset () = self#set 0 end",
        "class type c = object method get : int method set : int -> unit end",
        "class virtual ['a] stack = object val mutable items : 'a list = [] method virtual pop : 'a end",
        "class derived n = object inherit base n as super method! get = super#get + 1 initializer print_int n end",
        "class c : int -> object method get : int end",
        "let o = object val x = 1 method private succ x = x + 1 method copy = {< x = x + 1 >} end",
        "let run () = let c = new counter 0 in c#incr; c#get",
    ] {
        valid(source);
    }
}

#[test]
fn attributes_and_extension_payloads() {
    for source in [
        "[@@@warning \"-32\"]\nlet[@inline] f x = (x [@trace]) [@@inline always]",
        "type t = { value : int [@default 0] } [@@deriving show, eq]",
        "type t = A [@name \"a\"] | B [@@deriving sexp]",
        "let x = [%foo 1 + 2]\nlet y = [%bar: int list]",
        "let%bind x = action () in return x",
        "[%%test let x = 1]\n[%%extension.id: val x : int]",
        "let f x = match%lwt x with Some y -> [%pattern? Some z when z > 0] | _ -> [%fallback]",
        "let sql = {%sql|select 1|}",
    ] {
        valid(source);
    }
}

#[test]
fn malformed_or_truncated_inputs_are_diagnosed_losslessly() {
    for source in [
        "(* unfinished",
        "(* outer (* inner *)",
        "let x = \"no end",
        "let q = {a|no |b}",
        "let = 42",
        "let x =",
        "let f (x : ) = x",
        "let x = 1 +",
        "let x = (1, 2",
        "let y = [|1; 2",
        "let x = {a = 1; b =",
        "let* a = f () in",
        "let f = function | Some ->",
        "let f = function A as -> 1",
        "match x with |",
        "if ok then",
        "module M = struct let x = 1",
        "module type S = sig val f :",
        "type t = { x : }",
        "type 'a t = [] | (::",
        "let x = [%foo",
        "for i = 0 to n do",
        "let x = begin x + )",
        "val : int",
        "`",
    ] {
        let tree = parse_ocaml(source);
        assert_eq!(tree.live_root.text(text), source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
    }
}

#[test]
fn every_utf8_prefix_round_trips() {
    for source in [
        "(* outer (* inner *) *)\r\nlet café x' = {msg|λ |no} 😃|msg}\r\n",
        "module type M = sig type 'a t val get : 'a t -> 'a end\n",
        "let f x = match x with Some _ as y, _ -> y | _ -> None\n",
        "let update r = let* n = read () in { r with count = n + 1 }\n",
        "let broken = [| ) ; § ; 'x' (* truncated",
    ] {
        for end in source.char_indices().map(|(i, _)| i).chain([source.len()]) {
            let prefix = &source[..end];
            assert_eq!(parse_ocaml(prefix).live_root.text(text), prefix);
        }
    }
}

#[test]
fn highlight_tokens_and_context_rules() {
    use ast::SyntaxKind::*;
    use lignin_std::highlight::{HighlightKind as Role, HighlightStep::*};

    let table = OcamlLanguage::HIGHLIGHT;
    for (kind, role) in [
        (KwLet, Role::Keyword),
        (KwModule, Role::Keyword),
        (LetOp, Role::Keyword),
        (AndOp, Role::Keyword),
        (KwTrue, Role::Boolean),
        (BlockComment, Role::Comment),
        (CommentString, Role::Comment),
        (TypeVar, Role::Type),
        (IDENT, Role::Variable),
        (OPTLABEL, Role::Parameter),
        (CHAR, Role::String),
        (STRING, Role::String),
        (QuotedOpen, Role::String),
        (QuotedText, Role::String),
        (QuotedEnd, Role::String),
        (INTEGER, Role::Number),
        (FLOAT, Role::Number),
        (ARROW, Role::Operator),
        (LARRAY, Role::Punctuation),
        (ItemAttr, Role::Attribute),
    ] {
        assert_eq!(table.tokens[kind as usize], Some(role), "{kind:?}");
    }
    for (token, node, role) in [
        (IDENT, FunctionBindingName, Role::Function),
        (IDENT, ExternalItemName, Role::Function),
        (IDENT, NamedParam, Role::Parameter),
        (IDENT, MethodTail, Role::Method),
        (IDENT, FieldPath, Role::Property),
        (IDENT, TypePath, Role::Type),
        (UIDENT, Tag, Role::Tag),
        (UIDENT, ModulePrefix, Role::Namespace),
    ] {
        assert!(
            table
                .rules
                .iter()
                .any(|rule| rule.token == Some(token as u16)
                    && rule.path == [Node(node as u16)]
                    && rule.role == Some(role)),
            "{token:?} in {node:?}"
        );
    }
    assert!(
        table
            .rules
            .iter()
            .any(|rule| rule.token == Some(IDENT as u16)
                && rule.path == [Node(NameExpr as u16), Field(CallExpr as u16, 0, None)]
                && rule.role == Some(Role::Function))
    );
}

#[cfg(feature = "sem")]
#[test]
fn control_flow_splits_cases_and_exception_handlers() {
    use lignin_base::BoundaryId;
    use lignin_sem::{BodyCfg, CfgBranchKind, CfgEdgeKind, StaticSemanticLanguage};

    let cfg = |source| {
        let tree = parse_ocaml(source);
        assert!(tree.diagnostics.is_empty());
        BodyCfg::build_from_green(
            BoundaryId::ROOT,
            &tree.erased_skeleton,
            &tree.skeleton_ast_ids,
            &OcamlLanguage::cfg_kinds(),
        )
    };
    for source in [
        "match n with 0 -> zero () | _ -> more ()",
        "function A -> a () | B -> b ()",
    ] {
        let graph = cfg(source);
        assert_eq!(
            graph
                .branch_edges
                .iter()
                .filter(|e| e.kind == CfgBranchKind::True)
                .count(),
            2
        );
    }
    let graph = cfg("try run () with Exit -> stop () | Failure _ -> retry ()");
    assert_eq!(
        graph
            .edges
            .iter()
            .filter(|e| e.kind == CfgEdgeKind::Exceptional)
            .count(),
        2
    );
}

#[cfg(feature = "ql")]
#[test]
fn rewrite_fragments_prefer_expressions_over_ambiguous_patterns() {
    use ast::SyntaxKind::{ConsExpr, NameExpr, TupleExpr};
    use lignin_ql::rewrite::parse_expression;
    use lignin_std::StaticSyntaxAdapter;

    let driver = StaticSyntaxAdapter::<OcamlLanguage>(std::marker::PhantomData);
    for (source, kind) in [("x", NameExpr), ("x :: xs", ConsExpr), ("x, y", TupleExpr)] {
        let (root, _) = parse_expression(&driver, source).unwrap();
        assert_eq!(root.kind(), kind as u16, "{source}");
        assert_eq!(root.text(text), source);
    }
}

#[cfg(feature = "workspace")]
mod queries {
    use super::*;
    use lignin_db::{DatalogSession, RootKind, VfsPath, Workspace, rewrite};
    use lignin_ql::parse_ligq;

    #[test]
    fn query_projects_signature_functions_and_labeled_arguments() {
        let mut ws = Workspace::new();
        let lang = ws.register::<OcamlLanguage>().unwrap();
        ws.add_file(
            VfsPath::new("sample.mli"),
            RootKind::Workspace,
            lang,
            "val scale : int -> by:int -> int",
        );
        ws.add_file(
            VfsPath::new("sample.ml"),
            RootKind::Workspace,
            lang,
            "let scale x ~by = x * by\nlet answer = scale 6 ~by:7\nlet other = scale 7 ~by:6",
        );
        let program = parse_ligq(
            r#"
            (query
              (match ?decl (ocaml::ValItem name: "scale"))
              (emit-diagnostic :kind "signature" :node ?decl))
            (query
              (match ?decl (FunctionDecl name: "scale" params: (?x ?by)))
              (emit-diagnostic :kind "definition" :node ?decl))
            (query
              (match ?call (CallExpr callee: "scale" args: (?x ?by)))
              (call_argument ?call 0 ?first)
              (token_text ?first "6")
              (call_argument ?call 1 ?second)
              (token_text ?second "7")
              (emit-diagnostic :kind "call" :node ?call))
        "#,
        )
        .unwrap();
        let session = DatalogSession::run_program(&ws.snapshot(), &program).unwrap();
        for query in &program.queries {
            assert_eq!(
                session.engine.relation(&query.rule.head.predicate).len(),
                1,
                "{}",
                query.emit.kind
            );
        }
    }

    #[test]
    fn rewrite_preserves_precedence_and_trivia() {
        let mut ws = Workspace::new();
        let lang = ws.register::<OcamlLanguage>().unwrap();
        let source = "let result n = (* keep *) double n * 3\n";
        let file = ws.add_file(VfsPath::new("sample.ml"), RootKind::Workspace, lang, source);
        let program = parse_ligq(
            r#"
            (rewrite expand-double
              (when (match ?call (CallExpr callee: "double" args: (?arg))))
              (replace ?call "$?arg + $?arg"))
        "#,
        )
        .unwrap();
        let changes =
            rewrite::plan(&mut ws, &[(file, "sample.ml".into(), lang)], &program).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].text.as_ref(),
            "let result n = (* keep *) (n + n) * 3\n"
        );
        valid(&changes[0].text);
    }
}
