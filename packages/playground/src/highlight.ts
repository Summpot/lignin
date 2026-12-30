import { HighlightStyle, highlightingFor, syntaxHighlighting } from '@codemirror/language';
import { RangeSetBuilder, type EditorState } from '@codemirror/state';
import { Decoration } from '@codemirror/view';
import { tags } from '@lezer/highlight';
import type { Mark } from './tree';

// The Rust parser already knows the language. Only use CodeMirror's styling
// layer, with the same tags a CodeMirror language extension would emit.
const roles = {
  comment: tags.comment,
  keyword: tags.keyword,
  string: tags.string,
  regexp: tags.regexp,
  number: tags.number,
  boolean: tags.bool,
  null: tags.null,
  variable: tags.variableName,
  parameter: tags.definition(tags.variableName),
  function: tags.function(tags.variableName),
  method: tags.function(tags.propertyName),
  property: tags.propertyName,
  type: tags.typeName,
  namespace: tags.namespace,
  tag: tags.tagName,
  attribute: tags.attributeName,
  operator: tags.operator,
  punctuation: tags.punctuation,
  invalid: tags.invalid,
};

export type HighlightKind = keyof typeof roles;
export const theme = syntaxHighlighting(
  HighlightStyle.define(Object.entries(roles).map(([name, tag]) => ({ tag, class: 'tok-' + name }))),
);

export function decorations(state: EditorState, marks: Mark[]) {
  const styles = new Map<HighlightKind, Decoration>();
  const builder = new RangeSetBuilder<Decoration>();
  for (const { from, to, kind } of marks) {
    if (from >= to || to > state.doc.length) continue;
    let mark = styles.get(kind);
    if (!mark) {
      const cls = highlightingFor(state, [roles[kind]]);
      if (!cls) continue;
      mark = Decoration.mark({ class: cls });
      styles.set(kind, mark);
    }
    builder.add(from, to, mark);
  }
  return builder.finish();
}
