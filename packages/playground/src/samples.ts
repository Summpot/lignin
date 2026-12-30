import examples from './examples.json' with { type: 'json' };
export type Lang = keyof typeof examples;
export const names = Object.fromEntries(
  Object.entries(examples).map(([id, entry]) => [id, entry.title]),
) as Record<Lang, string>;

const query = `(query
  (match ?call
    (CallExpr callee: "increment" args: (?arg)))
  (emit-diagnostic
    :kind "increment-call"
    :node ?call))`;
const rewrite = `(rewrite inline-increment
  (when (match ?call
    (CallExpr callee: "increment" args: (?arg))))
  (replace ?call "$?arg + 1"))`;

export function sample(lang: Lang) {
  if (lang === 'python') {
    const { name, text, kind } = examples.python;
    return { name, text, kind, query, rewrite };
  }
  const { name, text, kind, target, replacement } = examples[lang];
  const pattern = lang === 'go' ? kind : lang + '::' + kind;
  return {
    name,
    text,
    kind,
    query: `(query
  (match ?node (${pattern}))
  (emit-diagnostic
    :kind "${kind}"
    :node ?node))`,
    rewrite: `(rewrite example
  (when (match ?node
    (${target})))
  (replace ?node ${JSON.stringify(replacement)}))`,
  };
}
