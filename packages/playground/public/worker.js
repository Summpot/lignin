// One worker owns all Rust documents. Only data crosses the worker boundary.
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
]);
let doc = null,
  active = '',
  text = '',
  useWorkspace = false,
  latest = 0;
const sourceLimit = 256 * 1024;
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
  if (!languages.has(language)) throw Error('不支持该语言');
  if (bytes(source) > sourceLimit) throw Error('源码超过 256 KiB，请精简输入。');
  if (program && bytes(program) > ruleLimit) throw Error('规则超过 32 KiB，请精简输入。');
  const analysis = useWorkspace || program !== null;
  const api = await load(analysis ? 'workspace/all' : 'syntax/' + language);
  // Loading can finish out of order. All document operations below this
  // check are synchronous and belong to the most recent request only.
  if (latest !== id) return;
  const t = performance.now();
  if (!doc || active !== language || !useWorkspace) {
    doc?.free();
    doc = null;
    doc = new api.Document(language, source);
    active = language;
    useWorkspace = analysis;
  } else if (text !== source) {
    doc.edit(...changes(text, source));
  }
  text = source;
  const tree = JSON.parse(doc.inspect());
  const ms = performance.now() - t;
  let result = null,
    problem = '',
    time = 0;
  if (program !== null) {
    const q = performance.now();
    try {
      result = JSON.parse(doc.query(program));
    } catch (e) {
      problem = String(e);
    }
    time = performance.now() - q;
  }
  postMessage({ id, tree, ms, result, problem, time, analysis });
}
self.onmessage = ({ data }) => {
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
    postMessage({ id: data.id, error: String(err) });
  });
};
