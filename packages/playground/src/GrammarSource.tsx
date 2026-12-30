import { useLayoutEffect, useMemo, useRef, useState, type ReactNode, type Ref } from 'react';
import { SearchQuery } from '@codemirror/search';
import { Text } from '@codemirror/state';
import { CaseSensitive, ChevronDown, ChevronUp, Regex, WholeWord, X } from 'lucide-react';
import { m } from './paraglide/messages.js';
import type { Mark, Span } from './tree';

type Props = {
  label: string;
  text: string;
  marks: Mark[];
  highlight?: Span;
  search?: Ref<HTMLInputElement>;
  onCloseSearch: () => void;
};

function matches(text: string, query: SearchQuery) {
  const ranges: Span[] = [];
  if (!query.valid) return ranges;
  const cursor = query.getCursor(Text.of(text.split('\n')));
  for (let found = cursor.next(); !found.done; found = cursor.next()) {
    const { from, to } = found.value;
    if (from < to) ranges.push({ from, to });
  }
  return ranges;
}

// The bundled grammars are small, immutable files. Merge the two ordered sets
// of ranges once so scrolling wrapped lines never rebuilds or measures rows.
function lines(text: string, marks: Mark[], hits: Span[], current: number) {
  let pos = 0,
    token = 0,
    match = 0;
  function boundary(span?: Span) {
    return !span ? Infinity : span.from > pos ? span.from : span.to;
  }
  const rows = text.split('\n').map((line, i) => {
    const end = pos + line.length;
    const parts: ReactNode[] = [];
    while (pos < end) {
      while (marks[token]?.to <= pos) token++;
      while (hits[match]?.to <= pos) match++;
      const mark = marks[token],
        hit = hits[match];
      const next = Math.min(end, boundary(mark), boundary(hit));
      let cls = mark?.from <= pos ? 'tok-' + mark.kind : '';
      if (hit?.from <= pos) cls += match === current ? ' grammar-current' : ' grammar-match';
      const part = text.slice(pos, next);
      parts.push(
        cls ? (
          <span key={pos} className={cls}>
            {part}
          </span>
        ) : (
          part
        ),
      );
      pos = next;
    }
    if (pos < text.length) parts.push('\n');
    pos++;
    return (
      <span key={i} className="grammar-line">
        {parts}
      </span>
    );
  });
  // Give the browser roughly a screenful at a time to paint and cache.
  const blockSize = 36;
  const blocks = [];
  for (let i = 0; i < rows.length; i += blockSize) {
    blocks.push(
      <span key={i} className="grammar-block">
        {rows.slice(i, i + blockSize)}
      </span>,
    );
  }
  return blocks;
}

export default function GrammarSource({ label, text, marks, highlight, search, onCloseSearch }: Props) {
  const source = useRef<HTMLPreElement>(null);
  const [options, setOptions] = useState({
    search: '',
    caseSensitive: false,
    wholeWord: false,
    regexp: false,
  });
  const [index, setIndex] = useState(0);
  const query = useMemo(() => new SearchQuery(options), [options]);
  const hits = useMemo(
    () => (search ? matches(text, query) : highlight ? [highlight] : []),
    [text, search, query, highlight],
  );
  const current = search ? index : 0;
  const content = useMemo(() => lines(text, marks, hits, current), [text, marks, hits, current]);
  useLayoutEffect(() => {
    source.current?.querySelector('.grammar-current')?.scrollIntoView({ block: 'center' });
  }, [hits, current]);
  function move(delta: number) {
    if (hits.length) setIndex((i) => (i + delta + hits.length) % hits.length);
  }
  return (
    <>
      {search && (
        <div className="grammar-find" role="search" aria-label={m.find_grammar()}>
          <input
            ref={search}
            autoFocus
            placeholder={m.find()}
            aria-label={m.find()}
            aria-invalid={!!options.search && !query.valid}
            value={options.search}
            onChange={(e) => {
              setOptions({ ...options, search: e.currentTarget.value });
              setIndex(0);
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && !e.nativeEvent.isComposing) move(e.shiftKey ? -1 : 1);
            }}
          />
          <span role="status">
            {hits.length ? index + 1 : 0} / {hits.length}
          </span>
          {(
            [
              ['caseSensitive', CaseSensitive, m.match_case()],
              ['wholeWord', WholeWord, m.by_word()],
              ['regexp', Regex, m.regexp()],
            ] as const
          ).map(([key, Icon, title]) => (
            <button
              key={key}
              className="icon"
              title={title}
              aria-label={title}
              aria-pressed={options[key]}
              onClick={() => {
                setOptions({ ...options, [key]: !options[key] });
                setIndex(0);
              }}
            >
              <Icon size={16} />
            </button>
          ))}
          <button
            className="icon"
            title={m.find_previous()}
            aria-label={m.find_previous()}
            disabled={!hits.length}
            onClick={() => move(-1)}
          >
            <ChevronUp size={16} />
          </button>
          <button
            className="icon"
            title={m.find_next()}
            aria-label={m.find_next()}
            disabled={!hits.length}
            onClick={() => move(1)}
          >
            <ChevronDown size={16} />
          </button>
          <button className="icon" title={m.close()} aria-label={m.close()} onClick={onCloseSearch}>
            <X size={15} />
          </button>
        </div>
      )}
      <pre
        ref={source}
        className="grammar-source"
        role="region"
        tabIndex={0}
        aria-label={label}
        onKeyDown={(e) => {
          if ((e.ctrlKey || e.metaKey) && e.key === 'a') {
            e.preventDefault();
            window.getSelection()?.selectAllChildren(e.currentTarget);
          }
        }}
      >
        {content}
      </pre>
    </>
  );
}
