# Data-dependent PEG predicates

These small grammars isolate decisions that recur in larger languages.
Run `cargo xtask verify-lir` from the repository root to exercise them with
the generated Rust, Cranelift and Wasmtime parsers.

| Grammar | Input | Decision |
| --- | --- | --- |
| [generic-call.lig](generic-call.lig) | `f<A.B<C.D<E>,F>>(x); a < b > c;` | A nested generic call followed by a comparison, a shared ambiguity in C#, TypeScript and C++ |
| [tsx.lig](tsx.lig) | `<Box><Row>value</Row></Box>` or `<T,>(arg: T) => arg` | Match nested tag names exactly, or parse a generic arrow |
| [typedef.lig](typedef.lig) | `typedef int T; { int T; T *x; } T *y;` | Multiplication inside the block and a pointer declaration outside it |

The bundled grammars use these techniques in
[C](../../grammars/c/c.lig), [C++](../../grammars/cpp/cpp.lig),
[C#](../../grammars/csharp/csharp.lig), [TypeScript](../../grammars/typescript/typescript.lig)
and [TSX](../../grammars/tsx/tsx.lig).

## Choosing a disambiguation strategy

| What distinguishes the alternatives? | Technique | Example |
| --- | --- | --- |
| A short, fixed token sequence | Use `peek` directly or to skip a more expensive test. | [Rust](../../grammars/rust/rust.lig) checks for `const` before probing function qualifiers. |
| A nested prefix, possibly with captured data | Probe just far enough to choose a tree rule with `matches`. | [Java](../../grammars/java/java.lig) follows type arguments and qualified names to the variable name. |
| A prefix that the tree parser can already parse | Use `try` and place `(cut)` at the first unambiguous point. | [Rust](../../grammars/rust/rust.lig) keeps a destructuring parameter after its colon even if its type is missing. |
| A common subtree whose meaning becomes clear at the next token | Use `@cover followed-by` to classify the subtree in place. | [JavaScript](../../grammars/javascript/javascript.lig) distinguishes `(x)` from the parameters of `(x) => x`. |

In a tree `choice`, guards and trials run in their declaration order before
the ordinary FIRST-set dispatch. Inside a predicate, `alt` tries every arm in
order until one succeeds. A successful arm stays selected even if a later
part of the enclosing sequence fails.

## Recognition

A predicate matches a prefix of the current token stream. Its body is an
implicit sequence. Use `(matches Name)` or `(matches Name argument)` inside
a guard or a Pratt operator's `:when`. The predicate starts with the active
lexer mode and previous token, including the language's semicolon insertion
rules. It has a private cursor and a mark in the symbol log. Both success and
failure return control to the same parser position with the original bindings.
Predicates cannot call tree rules or run their error recovery.

| Predicate expression | Meaning |
| --- | --- |
| `IDENT`, `"("`, `(tok IDENT "where")` | Consume a token by kind, static spelling or kind and exact text |
| `_`, `(at-eof)` | Consume one non-EOF token, or test for end of input |
| `(has-preceding-newline)`, `(is-joint-with-prev)` | Test trivia before the current token without consuming it |
| `(seq a b)`, `(alt a b)` | Sequence, or ordered choice that retries at the original position and symbol mark |
| `(? a)`, `(* a)`, `(+ a)` | Optional, zero or more, one or more. Repetition consumes greedily |
| `(ahead a)`, `(not a)` | Positive and negative lookahead. Both undo any writes in `a` |
| `P`, `(P arg)` | Invoke another predicate, optionally passing one argument |
| `(cut)` | Commit to the current arm of the nearest enclosing `alt` in this predicate. A cut cannot escape a call or lookahead |
| `(symbol-scope a)` | Discard bindings made by `a` on leaving the scope |

The compiler rejects direct and indirect left recursion, including paths
through nullable prefixes. It also rejects repetitions whose body can
succeed without consuming input. Fixed `peek` guards support up to 256
positions. Recursive predicates have no fixed token distance.

## Parameters and bindings

Place `(:param name type)` immediately after a rule's name. Omit it for
a rule without arguments. Call a parameterized tree rule as `(Rule argument)`
and pass the parameter by name to forward it. The file and explicit
rewrite entry points take no arguments.

| Type | Argument | Operation in a predicate |
| --- | --- | --- |
| `scalar` | An unsigned 32-bit integer, `(kind)` for the current token kind or `(length)` for its byte length | `(eq mode 1)` tests for equality. `(shorter-than n)` tests if the current token is shorter than `n` bytes |
| `text` | `(text)` captures the current token without trivia | `(same tag)` consumes the next token if its bytes match |
| `symbols` | `(symbols)` takes a snapshot of the current bindings | `(has env 1)` tests the class of the current spelling. `(at-top env)` tests if it matches the most recent binding in the snapshot |

The length and symbol tests do not consume input. The optional positive
multiplier in `(shorter-than n 2)` compares against twice `n`. For example,
the [C# grammar](../../grammars/csharp/csharp.lig) captures the length of
the dollar prefix of a raw interpolated string. With three dollars, one
or two consecutive braces are text and three to five start an interpolation.
A nested string pushes its own quote delimiter until its scope ends.

Text handles are interned by exact bytes for one parse. A symbol snapshot
records the length and version of the binding log. A later binding can
shadow a name without changing existing snapshots. Rewinding and appending
at the same depth creates a distinct version.

```lisp
(predicate TypeName (:param env symbols) (has env 1) IDENT)
(node Alias "typedef" "int" (field name (bind IDENT 1)) ";")
(node Object "int" (field name (bind IDENT 0)) ";")
(node Block (@symbol-scope) "{" (* (Statement (symbols))) "}")
```

`(bind IDENT 1)` consumes an identifier and binds its spelling to class
`1`. The grammar assigns the class numbers. The most recent declaration
wins, including a declaration of class `0`. In a tree rule the binding
occupies one token slot. `(@symbol-scope)` restores the previous bindings
when the node ends. A failed `try` restores its log mark, parameters,
context, events and diagnostics. In a tree node, one top-level `(cut)`
after a clean consuming prefix commits the innermost active `try`. A later
missing token then produces an error in the selected branch.

## Cover variants

```lisp
(node Group (@cover followed-by "=>" Parameters Parenthesized same-line)
  "(" (field value Expr) ")")
```

The rule consumes the closing parenthesis and leaves the arrow for the
caller. Both concrete kinds have a `value` field. A field declared as
`Group` can hold either variant. A choice containing `Group` exposes
`Parameters` and `Parenthesized` directly. Use `any-line` to allow a
newline before the delimiter. An optional `bindings` list after the line
policy validates the top-level expressions in the first variant. Nested
binding restrictions belong to the language grammar.

The TSX rule `(@cover matching name content.closing exact)` checks the opening and
closing names after parsing both. Both field paths must end in tokens or
both must end in nodes. For a compound name such as `UI.Card`, the check
compares each token in order, ignoring trivia. Use `ascii-insensitive`
for an HTML-style comparison.

## Cost and limits

Only recursive predicates that cannot reach a binding operation are
memoized. A cache entry records failure or the resulting cursor. Its key
includes the rule, byte offset, lexer mode, previous token, argument and
current symbol version. A parse allocates a 512-slot direct index and
256-entry FIFO ring on first use. After 32 conflicts a secondary hash
index points into the same ring. Every hit compares the full key.

Eviction can cause recomputation, so this bounded cache does not guarantee
linear time. The recognizer uses an explicit stack with a 16,384-frame
limit. It shares the parser's fuel and also limits predicate evaluation
to 1,000,000 instructions plus 128 per input byte across the parse.
Exhaustion raises a parser trap. It never silently selects another
alternative as a consequence of running out of fuel.
