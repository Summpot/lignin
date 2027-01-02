import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { sample, names } from '../packages/playground/src/samples.ts';
import { initialState, reduce, isRunning } from '../packages/playground/src/model.ts';
import { formatTree, makeTree, marksFor, positions, innermost } from '../packages/playground/src/tree.ts';
import { runInNewContext } from 'node:vm';
const read = (path) => readFileSync('packages/playground/' + path, 'utf8');
const load = async (path) => {
  const api = await import('../packages/playground/public/wasm/' + path + '/engine.js');
  await api.default({
    module_or_path: readFileSync('packages/playground/public/wasm/' + path + '/engine_bg.wasm'),
  });
  return api;
};
const shared = await load('workspace/all');
const roles = {
  python: ['increment', 'function'],
  go: ['Println', 'method'],
  javascript: ['h2', 'tag'],
  typescript: ['interface', 'keyword'],
  tsx: ['Card', 'tag'],
  rust: ['x', 'property'],
  java: ['next', 'method'],
  c: ['a', 'parameter'],
  cpp: ['T', 'type'],
  csharp: ['record', 'keyword'],
  json: ['"message"', 'property'],
  html: ['id', 'attribute'],
  css: ['var', 'function'],
  bash: ['greet', 'function'],
  ruby: ['class', 'keyword'],
  php: ['total', 'function'],
  julia: ['function', 'keyword'],
  regex: ['year', 'variable'],
  jsdoc: ['@param', 'keyword'],
  embedded_template: ['<%=', 'keyword'],
  ql: ['select', 'keyword'],
  ql_dbscheme: ['varchar', 'keyword'],
  lig: ['items', 'property'],
};
for (const lang of Object.keys(names))
  test(lang + ' • tree, query, rewrite', async () => {
    const sampleData = sample(lang);
    const { text, query, rewrite, kind } = sampleData;
    const mod = await load('syntax/' + lang);
    const doc = new mod.Document(lang, text),
      full = new shared.Document(lang, text);
    try {
      const raw = JSON.parse(doc.inspect());
      assert.deepEqual(raw, JSON.parse(full.inspect()));
      const tree = makeTree(raw, text);
      assert.equal(tree.issues.length, 0);
      assert.ok(tree.items.some((n) => n.kind === kind));
      assert.ok(tree.items.every((n) => n.to >= n.from && n.to <= text.length));
      const hits = JSON.parse(full.query(query));
      assert.ok(hits.rows.length > 0);
      assert.equal(hits.total, hits.rows.length);
      for (const hit of hits.rows) assert.equal(tree.byRow(hit.node)?.kind, kind);
      assert.equal(hits.rewritten, null);
      const rewritten = JSON.parse(full.query(rewrite)).rewritten;
      assert.equal(typeof rewritten, 'string');
      assert.notEqual(rewritten, text);
      if (lang === 'rust') assert.equal(rewritten, text.replace(/([xy]: i32)/g, 'pub $1'));
      if (lang === 'typescript') assert.equal(rewritten, text.replace('value: T', 'readonly value: T'));
      if (lang === 'cpp') assert.equal(rewritten, text.replace('T identity', 'constexpr T identity'));
      if (lang === 'ql_dbscheme') assert.equal(rewritten, '#indexed\n' + text);
      const preview = new mod.Document(lang, rewritten);
      try {
        assert.deepEqual(JSON.parse(preview.inspect()).diagnostics, []);
      } finally {
        preview.free();
      }
      assert.deepEqual(JSON.parse(full.inspect()), raw, 'previews must leave the document untouched');
      const [token, role] = roles[lang];
      assert.ok(tree.marks.some((m) => text.slice(m.from, m.to) === token && m.kind === role));
      if (lang === 'json') {
        const key = tree.items.find((n) => n.sample === '"message"' && n.token);
        assert.equal(key.field, 'key');
      }
      assert.equal(mod.Document.highlight_query(query), shared.Document.highlight_query(query));
      for (const [i, mark] of tree.marks.entries()) {
        assert.ok(mark.from < mark.to && mark.to <= text.length);
        if (i) assert.ok(mark.from >= tree.marks[i - 1].to);
      }
      if (lang === 'python') {
        assert.equal(hits.rows.length, 2);
        const first = tree.items.find((n) => n.kind === 'CallExpr');
        assert.equal(text.slice(first.from, first.to), 'increment(points)');
        assert.equal(innermost(tree.items, first.from, first.to, false), first.id);
        assert.equal(tree.point(first.from), '5:12');
        assert.ok(hits.rows.some((hit) => tree.byRow(hit.node) === first));
        const change = ' # 中文 🌿';
        full.edit(Buffer.byteLength(text), Buffer.byteLength(text), change);
        const edited = makeTree(JSON.parse(full.inspect()), text + change);
        const again = JSON.parse(full.query(query));
        assert.deepEqual(
          again.rows
            .map((hit) => {
              const n = edited.byRow(hit.node);
              assert.equal(n.kind, kind);
              return text.slice(n.from, n.to);
            })
            .sort(),
          ['increment(item)', 'increment(points)'],
        );
        assert.match(JSON.parse(full.query(rewrite)).rewritten, /return \(points \+ 1\) \* 2/);
      }
    } finally {
      doc.free();
      full.free();
    }
  });

test('a structural capture must occupy a whole token and produce a complete fragment', () => {
  const { text, rewrite } = sample('rust');
  const doc = new shared.Document('rust', text);
  try {
    for (const body of ['pub$?node', 'pub $?node /* $?node */', 'pub $?node :', 'pub $?node (']) {
      assert.throws(() => doc.query(rewrite.replace('pub $?node', body)), /invalid rewrite template/);
    }
    assert.equal(JSON.parse(doc.inspect()).diagnostics.length, 0);
  } finally {
    doc.free();
  }
});

test('tree text preserves fields, coordinates and escaped snippets, with optional tokens', () => {
  const text = '{\n  "文": true\n}';
  const doc = new shared.Document('json', text);
  try {
    const { items } = makeTree(JSON.parse(doc.inspect()), text);
    const pair = items.find((n) => n.kind === 'Pair');
    assert.equal(
      formatTree(items, false),
      [
        'Document [1:1 – 3:2]',
        '  value: Object [1:1 – 3:2]',
        '    members: Members [2:3 – 2:12] "\\"文\\": true"',
        '      first: Pair [2:3 – 2:12] "\\"文\\": true"',
        '        value: BooleanValue [2:8 – 2:12] "true"',
      ].join('\n'),
    );
    assert.equal(
      formatTree(items, true, pair.id),
      [
        'first: Pair [2:3 – 2:12] "\\"文\\": true"',
        '  key: STRING [2:3 – 2:6] "\\"文\\""',
        '  COLON [2:6 – 2:7] ":"',
        '  value: BooleanValue [2:8 – 2:12] "true"',
        '    value: TRUE [2:8 – 2:12] "true"',
      ].join('\n'),
    );
    assert.equal(formatTree(items, false, pair.children[0]), '');
    assert.equal(formatTree([], true), '');
  } finally {
    doc.free();
  }
});

test('ASCII byte offsets and line starts map directly to editor positions', () => {
  const source = 'one\n\n' + 'a'.repeat(1_048_576) + '\n';
  const { at, lines, locate, point } = positions(source);
  assert.deepEqual(lines, [0, 4, 5, source.length]);
  assert.equal(at(-1), 0);
  assert.equal(at(source.length + 1), source.length);
  assert.equal(locate([2, 1_048_575]), source.length - 2);
  assert.equal(locate([4, 0]), source.length);
  assert.equal(point(source.length), '4:1');
});

test('Unicode location and edit offsets', () => {
  const ctx = { self: {}, TextEncoder };
  runInNewContext(read('public/worker.js'), ctx);
  const source = '🍂a 文\n第二行 😀';
  const reader = positions(source);
  assert.equal(reader.at(4), 2);
  assert.equal(reader.locate([1, 9]), source.indexOf(' 😀'));
  for (const next of [
    source + '🙌',
    source.replace('😀', '😃'),
    source.replace('🍂', '🗓'),
    source.replace('第二行', '🌿'),
    'a',
    '',
  ]) {
    const [from, end, part] = ctx.changes(source, next);
    const input = Buffer.from(source);
    assert.equal(
      Buffer.concat([input.subarray(0, from), Buffer.from(part), input.subarray(end)]).toString(),
      next,
    );
  }
});
test('malformed JSON diagnostics', () => {
  const doc = new shared.Document('json', '{"a":}');
  const tree = makeTree(JSON.parse(doc.inspect()), '{"a":}');
  assert.ok(tree.issues.length > 0);
  doc.free();
});

test('switching languages keeps drafts separate and discards late results', () => {
  let state = initialState('python');
  const first = state.job;
  state = reduce(state, { type: 'source', text: 'increment(3)' });
  state = reduce(state, { type: 'rule', text: ';; local rule' });
  state = reduce(state, { type: 'mode', mode: 'rewrite' });
  state = reduce(state, { type: 'rule', text: ';; local rewrite' });
  const edited = state.job;
  state = reduce(state, { type: 'open', lang: 'json' });
  assert.equal(state.draft.text, sample('json').text);
  assert.equal(reduce(state, { type: 'done', job: first, report: {} }), state);
  assert.equal(reduce(state, { type: 'failed', job: edited, message: 'timeout' }), state);
  state = reduce(state, { type: 'open', lang: 'python' });
  assert.equal(state.job.source, 'increment(3)');
  assert.equal(state.draft.query, ';; local rule');
  assert.equal(state.draft.rewrite, ';; local rewrite');
  state = reduce(state, { type: 'open', lang: 'python' });
  assert.equal(state.draft.text, sample('python').text);
  assert.equal(state.draft.query, sample('python').query);
});

test('cancelling a query invalidates its reply and reparses the latest text', () => {
  const edited = reduce(initialState('python'), { type: 'source', text: 'increment(7)' });
  const running = reduce(edited, { type: 'run' });
  assert.ok(isRunning(running));
  assert.equal(running.job.program, edited.draft.query);
  assert.equal(running.job.source, 'increment(7)');
  const stopped = reduce(running, { type: 'stop' });
  assert.equal(isRunning(stopped), false);
  assert.equal(stopped.panel, null);
  assert.equal(stopped.job.source, running.job.source);
  assert.equal(reduce(stopped, { type: 'done', job: running.job, report: {} }), stopped);
  const changed = reduce(running, { type: 'rule', text: ';; updated' });
  assert.equal(isRunning(changed), false);
  assert.equal(changed.panel, null);
});

test('after querying, the call stays selected even when the callee starts at the same offset', () => {
  let state = initialState('python');
  const doc = new shared.Document('python', state.draft.text);
  try {
    const tree = makeTree(JSON.parse(doc.inspect()), state.draft.text);
    const report = {
      tree,
      result: null,
      parseMs: 1,
      reused: false,
      inspectMs: 0.5,
      mapMs: 0.1,
      queryMs: null,
      problem: '',
    };
    state = reduce(state, { type: 'done', job: state.job, report });
    const call = tree.items[state.active];
    assert.equal(call.kind, 'CallExpr');
    state = reduce(state, { type: 'run' });
    const result = JSON.parse(doc.query(state.job.program));
    state = reduce(state, { type: 'done', job: state.job, report: { ...report, result, queryMs: 3 } });
    assert.equal(state.active, call.id);
    assert.equal(state.panel, 'results');
    assert.equal(reduce(state, { type: 'mode', mode: 'rewrite' }).report.queryMs, null);
    assert.equal(reduce(state, { type: 'rule', text: '' }).report.queryMs, null);
    state = reduce(state, { type: 'tokens', value: true });
    state = reduce(state, { type: 'select', span: { from: call.from, to: call.from } });
    assert.ok(tree.items[state.active].token);
    state = reduce(state, { type: 'tokens', value: false });
    assert.equal(tree.items[state.active].kind, 'NameExpr');
  } finally {
    doc.free();
  }
});

test('query styles remain available without the workspace module', async () => {
  const { Document } = await load('syntax/json');
  const source = '; 🌱\n(match ?node (json::Pair key: "你好;🌿"))';
  const ranges = JSON.parse(Document.highlight_query(source));
  const parts = marksFor(ranges, positions(source).at).map(({ from, to, kind }) => [
    source.slice(from, to),
    kind,
  ]);
  assert.deepEqual(
    parts.filter(([, kind]) => kind !== 'punctuation'),
    [
      ['; 🌱', 'comment'],
      ['match', 'keyword'],
      ['?node', 'variable'],
      ['json', 'namespace'],
      ['::', 'operator'],
      ['Pair', 'type'],
      ['key:', 'property'],
      ['"你好;🌿"', 'string'],
    ],
  );
});

test('retry runs the failed program again and editing a failed rule restarts parsing', () => {
  const running = reduce(initialState('python'), { type: 'run' });
  const failed = reduce(running, { type: 'failed', job: running.job, message: 'engine_error' });
  assert.equal(failed.error.message, 'engine_error');
  const retry = reduce(failed, { type: 'retry' });
  assert.equal(retry.job.program, running.draft.query);
  assert.notEqual(retry.job, running.job);
  assert.equal(retry.error, undefined);
  const edit = reduce(failed, { type: 'rule', text: '(query' });
  assert.equal(edit.job.program, null);
  assert.equal(edit.job.source, running.draft.text);
});

test('all UI locales have matching messages and placeholders', () => {
  const { baseLocale, locales } = JSON.parse(read('project.inlang/settings.json'));
  const schema = (locale) =>
    Object.fromEntries(
      Object.entries(JSON.parse(read('messages/' + locale + '.json'))).map(([key, value]) => {
        const inputs = JSON.stringify(value).match(/\{[a-z_]+\}/g) ?? [];
        return [key, [...new Set(inputs)].sort()];
      }),
    );
  for (const locale of locales) assert.deepEqual(schema(locale), schema(baseLocale), locale);
});

test('stage timings separate parsing, inspection and queries and exclude loading and cleanup', async () => {
  let now = 0;
  const reports = [];
  const ctx = { TextEncoder, self: {}, performance: { now: () => now }, postMessage: (r) => reports.push(r) };
  runInNewContext(read('public/worker.js'), ctx);
  ctx.load = async () => {
    now += 100;
    return {
      Document: class {
        constructor() {
          now += 3;
        }
        edit() {
          now += 2;
        }
        inspect() {
          now += 47;
          return '{}';
        }
        query(program) {
          now += 7;
          if (program === 'invalid') throw Error('bad query');
          return '{}';
        }
        free() {
          now += 10;
        }
      },
    };
  };
  const run = (source, program) => ctx.run({ id: 0, language: 'python', source, program });
  await run('x', null);
  await run('x', 'query');
  await run('y', 'query');
  await run('y', 'another query');
  await run('y', 'invalid');
  await run('z', null);
  assert.deepEqual(
    reports.map((r) => [r.parseMs, r.reused, r.inspectMs, r.queryMs]),
    [
      [3, false, 47, null],
      [3, false, 47, 7],
      [2, false, 47, 7],
      [2, true, 47, 7],
      [2, true, 47, 7],
      [2, false, 47, null],
    ],
  );
  assert.match(reports[4].problem, /bad query/);
});

test('the grammar viewer highlights the checked-in sources and follows extends in order', async () => {
  const grammars = {};
  for (const id of Object.keys(names)) {
    grammars[id] = read('public/grammars/' + id + '.lig');
    assert.equal(grammars[id], readFileSync('grammars/' + id + '/' + id + '.lig', 'utf8'));
  }
  const ctx = { self: { grammars }, TextEncoder };
  runInNewContext(read('public/worker.js'), ctx);
  const lig = await load('syntax/lig');
  ctx.load = async (id) => {
    assert.equal(id, 'syntax/lig');
    return lig;
  };
  const bases = { cpp: ['c'], typescript: ['javascript'], tsx: ['typescript', 'javascript'] };
  for (const id of Object.keys(names)) {
    const { kind } = sample(id);
    const files = await ctx.grammarFiles(id, kind);
    assert.deepEqual(
      Array.from(files, (f) => f.id),
      [id, ...(bases[id] ?? [])],
    );
    assert.ok(files.every((f) => f.highlights.length > 0));
    const match = files.find((f) => f.target?.declaration) ?? files.find((f) => f.target);
    assert.ok(match, id + ' should locate ' + kind);
    const bytes = Buffer.from(match.source.replace(/\r\n?/g, '\n'));
    assert.equal(bytes.subarray(match.target.from, match.target.to).toString(), kind);
  }
  const inherited = await ctx.grammarFiles('tsx', 'Program');
  assert.equal(inherited.find((f) => f.target?.declaration).id, 'javascript');
});
