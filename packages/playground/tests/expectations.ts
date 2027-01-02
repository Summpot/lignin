import type { HighlightKind } from '../src/highlight';
import type { Lang } from '../src/samples';

type Expectation = [kind: string, token: string, role: HighlightKind, preview: string];

export const expectations = {
  python: ['CallExpr', 'increment', 'function', 'return (points + 1) * 2'],
  go: ['CallExpr', 'Println', 'method', 'greet("dear " + "Lignin")'],
  javascript: ['FuncDecl', 'h2', 'tag', '<strong>{title}</strong>'],
  typescript: ['FuncDecl', 'interface', 'keyword', 'readonly value: T;'],
  tsx: ['JsxElement', 'Card', 'tag', '<Entry data={item} />'],
  rust: ['StructItem', 'x', 'property', 'pub x: i32,'],
  java: ['MethodDecl', 'next', 'method', 'return value + 2;'],
  c: ['FuncDecl', 'a', 'parameter', 'return b + a;'],
  cpp: ['FuncDecl', 'T', 'type', 'constexpr T identity(T x)'],
  csharp: ['MethodDecl', 'record', 'keyword', 'Value.ToString()'],
  json: ['Pair', '"message"', 'property', '"enabled": false'],
  html: ['Element', 'id', 'attribute', '<p>Welcome to Lignin</p>'],
  css: ['Declaration', 'var', 'function', '#285faa'],
  bash: ['FuncDecl', 'greet', 'function', '"Welcome, $name!"'],
  ruby: ['MethodDecl', 'class', 'keyword', 'sum + 10'],
  php: ['FuncDecl', 'total', 'function', '$price * $count + 10'],
  julia: ['CallExpr', 'function', 'keyword', 'return x * 3'],
  regex: ['NamedGroup', 'year', 'variable', '(?<month>0[0-9]|1[0-9])'],
  jsdoc: ['ParamTag', '@param', 'keyword', 'The distance in pixels.'],
  embedded_template: ['OutputDirective', '<%=', 'keyword', '<%= user.display_name %>'],
  ql: ['CallExpr', 'select', 'keyword', '"main.js"'],
  ql_dbscheme: ['Column', 'varchar', 'keyword', '#indexed'],
  ocaml: ['CallExpr', 'let', 'keyword', '(points + points) * 3'],
  scala: ['DefDecl', 'def', 'keyword', ': Int = price * count'],
  haskell: ['CallExpr', 'module', 'keyword', 'score points = points + 5'],
  verilog: ['ModuleDecl', 'module', 'keyword', "count + 8'd1"],
  agda: ['FunctionClause', 'data', 'keyword', 'one = suc zero'],
  fluent: ['Message', 'NUMBER', 'function', 'NUMBER($amount, minimumFractionDigits: 2)'],
  lig: ['RuleDecl', 'items', 'property', '(field names (* ID))'],
} satisfies Record<Lang, Expectation>;
