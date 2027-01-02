import { useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import {
  ChevronRight,
  ChevronDown,
  Search,
  X,
  ListTree,
  ChevronsDownUp,
  ChevronsUpDown,
  Copy,
  Check,
} from 'lucide-react';
import { ancestors, formatTree, type Item } from './tree';
import { copyShortcut } from './clipboard';
import { m } from './paraglide/messages.js';

type Props = {
  failed: boolean;
  items: Item[];
  active: number;
  tokens: boolean;
  onTokens: (enabled: boolean) => void;
  onPick: (item: Item) => void;
  copied: boolean;
  onCopy?: (text: string) => void;
};
type Row = { id: number; depth: number; open: boolean; branch: boolean };
const ROW_HEIGHT = 28;
const OVERSCAN = 8;
// Move the rendered window in blocks, keeping a buffer above and below it.
function windowStart(scrollTop: number) {
  const block = Math.floor(scrollTop / (ROW_HEIGHT * OVERSCAN));
  return Math.max(0, (block - 1) * OVERSCAN);
}

function visibleRows(
  items: Item[],
  children: number[][],
  opened: Set<number>,
  filter: string,
  tokens: boolean,
) {
  const term = filter.trim().toLowerCase();
  const matches = new Set<number>();
  if (term) {
    for (const n of items) {
      if (!tokens && n.token) continue;
      if (!n.kind.toLowerCase().includes(term) && !n.field.toLowerCase().includes(term)) continue;
      let id = n.id;
      while (id >= 0 && !matches.has(id)) {
        matches.add(id);
        id = items[id].parent;
      }
    }
  }
  const output: Row[] = [];
  const stack = items.length ? [[0, 0]] : [];
  while (stack.length) {
    const [id, depth] = stack.pop()!;
    if (term && !matches.has(id)) continue;
    const open = !!term || opened.has(id);
    const group = children[id];
    output.push({ id, depth, open, branch: group.length > 0 });
    if (open) for (let i = group.length - 1; i >= 0; i--) stack.push([group[i], depth + 1]);
  }
  return output;
}
export default function TreeView({ items, active, tokens, onTokens, onPick, failed, copied, onCopy }: Props) {
  const [opened, setOpened] = useState(() => new Set<number>());
  const [filter, setFilter] = useState('');
  const [start, setStart] = useState(0);
  const [height, setHeight] = useState(0);
  const pane = useRef<HTMLDivElement>(null);
  const previous = useRef<Item[]>([]);
  const reveal = useRef(false);
  const info = useMemo(
    () => ({
      children: items.map((n) => (tokens ? n.children : n.children.filter((i) => !items[i].token))),
      count: tokens ? items.length : items.reduce((sum, n) => sum + Number(!n.token), 0),
    }),
    [items, tokens],
  );
  const rows = useMemo(
    () => visibleRows(items, info.children, opened, filter, tokens),
    [items, info, opened, filter, tokens],
  );
  const shown = rows.slice(start, start + Math.ceil(height / ROW_HEIGHT) + 3 * OVERSCAN);
  const expanded = rows.length === info.count;
  const toggleLabel = expanded ? m.collapse_all() : m.expand_all();
  const canCopy = !!onCopy && !failed && items.length > 0;
  const copyHint = m.copy_subtree({ shortcut: copyShortcut });

  useLayoutEffect(() => {
    const el = pane.current!;
    const observer = new ResizeObserver(() => setHeight(el.clientHeight));
    setHeight(el.clientHeight);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  // Open the path for a new selection. A manual fold must not trigger this effect.
  useLayoutEffect(() => {
    if (!items[active]) return;
    const fresh = previous.current !== items;
    previous.current = items;
    const route = ancestors(items, active);
    setOpened((prev) => {
      const next = fresh
        ? new Set([0, ...items[0].children.filter((i) => !items[i].token).slice(0, 1)])
        : new Set(prev);
      for (const id of route) {
        next.add(id);
        if (fresh)
          for (const child of items[id].children) {
            if (['CallArgs', 'ArgList'].includes(items[child].kind)) next.add(child);
          }
      }
      return next;
    });
  }, [items, active]);
  useLayoutEffect(() => {
    reveal.current = true;
  }, [items, active, height, tokens]);
  useLayoutEffect(() => {
    const el = pane.current!;
    if (!reveal.current || !height) return;
    const i = rows.findIndex((r) => r.id === active);
    if (i < 0) return;
    reveal.current = false;
    const y = i * ROW_HEIGHT;
    if (y < el.scrollTop || y + ROW_HEIGHT > el.scrollTop + height) {
      el.scrollTop = Math.max(0, y - height * 0.42);
      setStart(windowStart(el.scrollTop));
    }
  }, [rows, height, active]);
  function toggle(id: number) {
    setOpened((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }
  function applyFilter(value: string) {
    setFilter(value);
    pane.current!.scrollTop = 0;
    setStart(0);
    if (!value) reveal.current = true;
  }
  function all() {
    setFilter('');
    setOpened(expanded ? new Set([0]) : new Set(items.map((n) => n.id)));
    pane.current!.scrollTop = 0;
    setStart(0);
  }
  function keys(e: KeyboardEvent<HTMLDivElement>) {
    const i = rows.findIndex((r) => r.id === active);
    const row = rows[i];
    if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'c') {
      if (canCopy && row) {
        e.preventDefault();
        onCopy(formatTree(items, tokens, active));
      }
      return;
    }
    let dest = -1;
    switch (e.key) {
      case 'ArrowDown':
        dest = rows[Math.min(rows.length - 1, i + 1)]?.id;
        break;
      case 'ArrowUp':
        dest = rows[Math.max(0, i - 1)]?.id;
        break;
      case 'Home':
        dest = rows[0]?.id;
        break;
      case 'End':
        dest = rows.at(-1)?.id ?? -1;
        break;
      case 'ArrowRight':
        if (row?.branch && !row.open) toggle(active);
        else if (row?.branch && rows[i + 1]?.depth === row.depth + 1) dest = rows[i + 1].id;
        break;
      case 'ArrowLeft':
        if (row?.branch && row.open && !filter.trim()) toggle(active);
        else dest = items[active]?.parent;
        break;
      case 'Enter':
        if (row?.branch) toggle(active);
        break;
      default:
        return;
    }
    e.preventDefault();
    if (dest >= 0) onPick(items[dest]);
  }
  return (
    <>
      <div className="tree-toolbar">
        <div className="tree-title">
          <ListTree size={17} />
          <strong>{m.tree()}</strong>
          <span className="count">{info.count}</span>
        </div>
        <div className="toolbar-right">
          <div className="filter">
            <Search size={14} />
            <input
              aria-label={m.filter()}
              placeholder={m.find_node()}
              value={filter}
              onChange={(e) => applyFilter(e.target.value)}
            />
            {filter && (
              <button aria-label={m.clear_filter()} onClick={() => applyFilter('')}>
                <X size={13} />
              </button>
            )}
          </div>
          <label className="toggle">
            <input type="checkbox" checked={tokens} onChange={(e) => onTokens(e.target.checked)} />
            {m.tokens()}
          </label>
          <div className="tree-actions">
            <button className="icon" title={toggleLabel} aria-label={toggleLabel} onClick={all}>
              {expanded ? <ChevronsDownUp size={16} /> : <ChevronsUpDown size={16} />}
            </button>
            <button
              className="icon"
              title={copied ? m.copied() : m.copy_tree() + '\n' + copyHint}
              aria-label={m.copy_tree()}
              disabled={!canCopy}
              onClick={() => onCopy?.(formatTree(items, tokens))}
            >
              {copied ? <Check size={16} /> : <Copy size={16} />}
            </button>
          </div>
        </div>
      </div>
      <div
        className="tree-view"
        role="tree"
        tabIndex={0}
        aria-label={m.nodes()}
        aria-description={copyHint}
        aria-keyshortcuts="Control+C Meta+C"
        ref={pane}
        aria-activedescendant={shown.some((r) => r.id === active) ? 'tree-' + active : undefined}
        onScroll={(e) => setStart(windowStart(e.currentTarget.scrollTop))}
        onKeyDown={keys}
      >
        {!rows.length ? (
          <div className="tree-empty">{failed ? m.no_tree() : items.length ? m.no_nodes() : m.parsing()}</div>
        ) : (
          <div className="tree-space" style={{ height: rows.length * ROW_HEIGHT }}>
            <div className="tree-window" style={{ transform: 'translateY(' + start * ROW_HEIGHT + 'px)' }}>
              {shown.map((row) => {
                const n = items[row.id];
                const selected = n.id === active;
                return (
                  <div
                    key={n.id}
                    role="treeitem"
                    id={'tree-' + n.id}
                    aria-level={row.depth + 1}
                    aria-expanded={row.branch ? row.open : undefined}
                    aria-selected={selected}
                    className={
                      'tree-row' +
                      (selected ? ' current' : '') +
                      (n.token ? ' token' : '') +
                      (n.error ? ' error' : '')
                    }
                    title={n.kind + '  ' + n.range}
                    onClick={() => {
                      pane.current!.focus({ preventScroll: true });
                      onPick(n);
                    }}
                  >
                    <span
                      className="guides"
                      style={{ width: 'calc(' + Math.min(row.depth, 24) + ' * var(--indent, 17px))' }}
                    />
                    {row.branch ? (
                      <button
                        className="caret"
                        tabIndex={-1}
                        aria-label={row.open ? m.collapse({ kind: n.kind }) : m.expand({ kind: n.kind })}
                        onClick={(e) => {
                          e.stopPropagation();
                          toggle(n.id);
                        }}
                      >
                        {row.open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                      </button>
                    ) : (
                      <span className="leaf" />
                    )}
                    <span className="node-label">
                      {n.field && <span className="field">{n.field}:</span>}
                      <span className="kind">{n.kind}</span>
                      {n.sample && (!row.branch || selected || !row.open) && (
                        <span className="snippet">{n.sample}</span>
                      )}
                    </span>
                    <span className="coords">{n.range}</span>
                  </div>
                );
              })}
            </div>
          </div>
        )}
      </div>
    </>
  );
}
