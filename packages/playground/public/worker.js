// Each worker owns its Rust documents. Only data crosses the worker boundary.
const engines = new Map();
const languages = new Set([
  'go',
  'json',
  'javascript',
  'typescript',
  'tsx',
  'python',
  'rust',
  'java',
  'html',
  'css',
  'lig',
  'cpp',
  'c',
  'csharp',
  'bash',
  'ruby',
  'php',
  'julia',
  'regex',
  'jsdoc',
  'embedded_template',
  'ql',
  'ql_dbscheme',
  'ocaml',
  'scala',
  'haskell',
  'verilog',
  'agda',
  'fluent',
]);
let doc = null,
  active = '',
  text = '',
  useWorkspace = false,
  parseMs = 0,
  latest = 0;
const ruleLimit = 32 * 1024;
async function load(id) {
  if (!engines.has(id)) {
    const promise = (async () => {
      if (self.archive) {
        const files = self.archive[id];
        const api = files.create();
        const data = Uint8Array.from(atob(files.bin), (c) => c.charCodeAt(0));
        const bytes = new Blob([data]).stream().pipeThrough(new DecompressionStream('gzip'));
        await api.default({
          module_or_path: new Response(bytes, { headers: { 'Content-Type': 'application/wasm' } }),
        });
        return api;
      }
      const mod = await import('./wasm/' + id + '/engine.js');
      await mod.default();
      return mod;
    })();
    engines.set(id, promise);
    promise.catch(() => engines.delete(id));
  }
  return engines.get(id);
}
const bytes = (t) => new TextEncoder().encode(t).length;

// The grammar viewer runs in a separate worker. Never replace the editor's
// document or its incremental workspace with a grammar file.
async function grammarFiles(language, kind) {
  const api = await load('syntax/lig');
  const files = [];
  const symbol = new TextEncoder().encode(kind ?? '');
  while (language) {
    if (!languages.has(language) || files.some((file) => file.id === language))
      throw Error('Invalid base grammar');
    let source = self.grammars?.[language];
    if (source == null) {
      const response = await fetch('./grammars/' + language + '.lig');
      if (!response.ok) throw Error(response.statusText);
      source = await response.text();
    }
    // Use LF offsets for highlighting and preserve the original for downloads.
    const input = source.replace(/\r\n?/g, '\n');
    const grammar = new api.Document('lig', input);
    try {
      const { rows, kinds, highlights } = JSON.parse(grammar.inspect());
      const buffer = new TextEncoder().encode(input);
      let target;
      // Prefer a named declaration. Pratt operators such as CallExpr may
      // instead only occur as a symbol inside a precedence expression.
      for (const [parent, k, from, to, , , field] of rows) {
        if (kinds[k] !== 'SYMBOL' || to - from !== symbol.length) continue;
        if (!symbol.every((byte, i) => byte === buffer[from + i])) continue;
        const declaration = field === 'name' && kinds[rows[parent][1]].endsWith('Decl');
        if (!target || declaration) target = { from, to, declaration };
        if (declaration) break;
      }
      files.push({ id: language, source, highlights, target });
    } finally {
      grammar.free();
    }
    language = input.match(/^\s*\(extends\s+"[^"]*\/([a-z]+)\.lig"/m)?.[1];
  }
  return files;
}

const low = (s, i) => i < s.length && (s.charCodeAt(i) & 0xfc00) === 0xdc00;
function changes(a, b) {
  let i = 0,
    j = a.length,
    k = b.length;
  while (i < j && i < k && a[i] === b[i]) i++;
  if (i > 0 && (low(a, i) || low(b, i))) i--;
  while (j > i && k > i && a[j - 1] === b[k - 1]) {
    j--;
    k--;
  }
  if (low(a, j) || low(b, k)) {
    j++;
    k++;
  }
  return [bytes(a.slice(0, i)), bytes(a.slice(0, j)), b.slice(i, k)];
}
async function run({ id, source, language, program }) {
  if (!languages.has(language)) return postMessage({ id, error: 'unsupported' });
  if (program && bytes(program) > ruleLimit) return postMessage({ id, error: 'rule_limit' });
  const workspace = useWorkspace || program !== null;
  let api;
  try {
    api = await load(workspace ? 'workspace/all' : 'syntax/' + language);
  } catch {
    if (latest === id) postMessage({ id, error: 'engine_error' });
    return;
  }
  // Loading can finish out of order. All document operations below this
  // check are synchronous and belong to the most recent request only.
  if (latest !== id) return;
  // Time the Wasm document operation only. Reusing an unchanged document
  // for another query keeps the last parse measurement.
  let reused = false;
  if (!doc || active !== language || !useWorkspace) {
    doc?.free();
    doc = null;
    const start = performance.now();
    doc = new api.Document(language, source);
    parseMs = performance.now() - start;
    active = language;
    useWorkspace = workspace;
  } else if (text !== source) {
    const edit = changes(text, source);
    const start = performance.now();
    doc.edit(...edit);
    parseMs = performance.now() - start;
  } else {
    reused = true;
  }
  text = source;
  const inspectStart = performance.now();
  const tree = JSON.parse(doc.inspect());
  const inspectMs = performance.now() - inspectStart;
  let result = null,
    problem = '',
    queryMs = null;
  if (program !== null) {
    const q = performance.now();
    try {
      result = JSON.parse(doc.query(program));
    } catch (e) {
      problem = String(e);
    }
    queryMs = performance.now() - q;
  }
  postMessage({ id, tree, parseMs, reused, inspectMs, result, problem, queryMs });
}
self.onmessage = ({ data }) => {
  if ('grammar' in data) {
    grammarFiles(data.grammar, data.kind)
      .then((files) => postMessage({ files }))
      .catch(() => postMessage({ error: 'grammar_error' }));
    return;
  }
  // The syntax module already includes the .ligq highlighter. Editing a
  // rule shouldn't run a query, parse the source or load another module.
  if ('rule' in data) {
    const highlights =
      doc && bytes(data.rule) <= ruleLimit ? JSON.parse(doc.constructor.highlight_query(data.rule)) : [];
    postMessage({ ruleId: data.ruleId, highlights });
    return;
  }
  latest = data.id;
  run(data).catch((err) => {
    if (latest !== data.id) return;
    try {
      doc?.free();
    } catch {}
    doc = null;
    active = '';
    postMessage({ id: data.id, error: { detail: String(err) } });
  });
};
