# Grammar-owned highlighting

Use `Highlighter::new::<L>().highlight(&tree)` for a language implementing
`StaticSyntaxLanguage`. A tree walker can call `highlight_token(&token, emit)`
instead. Both return nonempty UTF-8 byte ranges and include comment and
shebang trivia, even on an empty final token.

## Declaring roles

Add a `highlight` form inside the grammar. For example, a grammar with a
`Label` node and an `Apply` node can give a name a different role when
it occurs in the target field of a call.

```lisp
(highlight
  (default operator)
  (tokens variable WORD)
  (tokens punctuation OPEN CLOSE)
  (tokens none RAW_TEXT)
  (rule function WORD Label (Apply target))
  (rule parameter WORD (Binding name))
  (rule method * Key (Entry :has Arguments))
  (rule property * Key))
```

The first matching `rule` wins. Otherwise the first matching `tokens`
declaration wins, followed by `default`. The implicit default is `none`,
which suppresses the span. Roles use the lowercase names defined by
[`HighlightKind`](../lignin-std/src/highlight.rs).

Each `rule` takes a role, a token name or `*`, and one or more steps.
Read the path from the token's parent outwards. Each step consumes one
named node, skipping anonymous lists and optional sequences.

| Step | Condition |
| --- | --- |
| `Label` | The current node is a `Label`. |
| `*` | Any named node matches. |
| `(Apply target)` | The token or previous node is in the `target` field of `Apply`. |
| `(Entry :has Arguments)` | The `Entry` has a direct `Arguments` child. |
| `(Group :first)` | The token or previous node occupies slot zero in its immediate container under `Group`. |

An extending grammar inherits its base declarations. Local declarations
come first within each precedence level. The compiler resolves every
reference against the final schema, including references in inherited
rules. Regenerate the parser after edits to update `ast::HIGHLIGHT_TABLE`.
