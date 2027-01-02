import type { HighlightKind } from './highlight';

export type Span = { from: number; to: number };
export type Mark = Span & { kind: HighlightKind };
export type Highlight = [number, number, HighlightKind];
export type Issue = Span & { code: number; message: string };
export type Item = Span & {
  id: number;
  kind: string;
  field: string;
  token: boolean;
  error: boolean;
  parent: number;
  children: number[];
  sample: string;
  range: string;
};
export type Raw = {
  kinds: Record<number, string>;
  rows: [number, number, number, number, boolean, boolean, string | null][];
  highlights: Highlight[];
  diagnostics: [number, number, number, string][];
};
export type Hits = { total: number; rows: { kind: string; node: number | null }[]; rewritten: string | null };

function offsets(text: string) {
  // ASCII byte and editor offsets coincide. Keep only the line starts for
  // these files instead of allocating a byte-to-UTF-16 table for every edit.
  if (!/[^\x00-\x7f]/.test(text)) {
    const lines = [0];
    for (let i = text.indexOf('\n'); i >= 0; i = text.indexOf('\n', i + 1)) lines.push(i + 1);
    const at = (byte: number) => Math.max(0, Math.min(byte, text.length));
    return { at, lines, starts: lines, byteLength: text.length };
  }
  const utf16 = new Uint32Array(text.length * 3 + 1),
    starts = [0],
    lines = [0];
  let b = 0,
    pos = 0;
  for (const c of text) {
    const code = c.codePointAt(0)!;
    const end = b + (code <= 127 ? 1 : code < 2048 ? 2 : code < 65536 ? 3 : 4);
    while (b < end) utf16[b++] = pos;
    pos += c.length;
    if (c === '\n') {
      starts.push(b);
      lines.push(pos);
    }
  }
  utf16[b] = pos;
  const at = (byte: number) => utf16[Math.max(0, Math.min(byte, b))];
  return { at, lines, starts, byteLength: b };
}
export function positions(text: string) {
  const { at, lines, starts, byteLength } = offsets(text);
  const locate = ([line, byte]: [number, number]) => at((starts[line] ?? byteLength) + byte);
  function point(offset: number) {
    let lo = 0,
      hi = lines.length;
    while (lo + 1 < hi) {
      const mid = (lo + hi) >> 1;
      if (lines[mid] <= offset) lo = mid;
      else hi = mid;
    }
    return lo + 1 + ':' + (offset - lines[lo] + 1);
  }
  return { at, locate, point, lines };
}

export function marksFor(highlights: Highlight[], at: (byte: number) => number): Mark[] {
  return highlights.map(([start, end, kind]) => ({ from: at(start), to: at(end), kind }));
}

export function makeTree(raw: Raw, text: string) {
  const { at, point, locate, lines } = positions(text);
  const items: Item[] = [],
    mapped: number[] = [],
    inherited: string[] = [];
  const marks = marksFor(raw.highlights, at);
  for (const [index, [p, rawKind, start, end, token, err, slot]] of raw.rows.entries()) {
    const kind = raw.kinds[rawKind];
    const parent = p < 0 ? -1 : mapped[p];
    const field = slot ?? inherited[p] ?? '';
    // Generated list containers can have no grammar name. Keep the parent field.
    if (kind === 'Unknown' && !token && p >= 0) {
      mapped[index] = parent;
      inherited[index] = field;
      continue;
    }
    let from = at(start),
      to = at(end);
    if (!token) {
      while (from < to && /\s/.test(text[from])) from++;
      while (to > from && /\s/.test(text[to - 1])) to--;
    }
    const id = items.length;
    mapped[index] = id;
    const frag = text.slice(from, Math.min(to, from + 30));
    const range = point(from) + (from === to ? '' : ' – ' + point(to));
    const item: Item = {
      id,
      kind,
      field,
      from,
      to,
      token,
      error: !token && err,
      parent,
      children: [],
      sample: frag.includes('\n') ? '' : frag + (to - from > 30 ? '…' : ''),
      range,
    };
    items.push(item);
    if (parent >= 0) items[parent].children.push(id);
  }
  const issues: Issue[] = raw.diagnostics.map(([code, start, end, message]) => ({
    code,
    from: at(start),
    to: at(end),
    message,
  }));
  const byRow = (row: number | null) => (row === null ? undefined : items[mapped[row]]);
  return { items, marks, issues, locate, lines, point, byRow };
}
export type Tree = ReturnType<typeof makeTree>;

// Copy the complete branch, independent of filtering, folding and virtualization.
export function formatTree(items: Item[], tokens: boolean, root = 0): string {
  const lines: string[] = [];
  const stack = [[root, 0]];
  while (stack.length) {
    const [id, depth] = stack.pop()!;
    const item = items[id];
    if (!item || (item.token && !tokens)) continue;
    const field = item.field ? item.field + ': ' : '';
    const sample = item.sample ? ' ' + JSON.stringify(item.sample) : '';
    lines.push('  '.repeat(depth) + field + item.kind + ' [' + item.range + ']' + sample);
    for (let i = item.children.length - 1; i >= 0; i--) stack.push([item.children[i], depth + 1]);
  }
  return lines.join('\n');
}

export function innermost(items: Item[], from: number, to: number, tokens: boolean) {
  let answer = 0;
  for (const item of items) {
    if (item.from > from) continue;
    if (item.to >= to && (item.to > from || item.from === item.to) && (tokens || !item.token))
      answer = item.id;
  }
  return answer;
}
export function ancestors(items: Item[], id: number) {
  const parents: number[] = [];
  while (id >= 0 && items[id]) {
    parents.push(id);
    id = items[id].parent;
  }
  return parents.reverse();
}
