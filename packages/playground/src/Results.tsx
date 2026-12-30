import { useLayoutEffect, useMemo, useRef } from 'react';
import { unifiedMergeView } from '@codemirror/merge';
import { EditorState } from '@codemirror/state';
import { EditorView } from '@codemirror/view';
import { Search, TriangleAlert, X } from 'lucide-react';
import { isRunning, type State } from './model';
import type { Item, Span } from './tree';

type Props = {
  state: State;
  onPick: (item: Item) => void;
  onJump: (span: Span) => void;
  onClose: () => void;
};
function Diff({ original, rewritten }: { original: string; rewritten: string }) {
  const host = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const editor = new EditorView({
      parent: host.current!,
      doc: rewritten,
      extensions: [
        EditorState.readOnly.of(true),
        EditorView.editable.of(false),
        EditorView.lineWrapping,
        EditorView.contentAttributes.of({ 'aria-label': '改写差异', tabindex: '0' }),
        unifiedMergeView({
          original,
          mergeControls: false,
          syntaxHighlightDeletions: false,
          collapseUnchanged: { margin: 2, minSize: 3 },
        }),
      ],
    });
    return () => editor.destroy();
  }, [original, rewritten]);
  return <div ref={host} className="editor diff" />;
}
export default function Results({ state, onPick, onJump, onClose }: Props) {
  const tree = state.report?.tree;
  const hits = state.report?.result;
  const rewrite = state.mode === 'rewrite';
  const diagnostics = state.panel === 'errors';
  const matches = useMemo(
    () =>
      (hits?.rows ?? [])
        .map((row) => ({ row, item: tree?.byRow(row.node) }))
        .sort((a, b) => (a.item?.from ?? Infinity) - (b.item?.from ?? Infinity)),
    [hits, tree],
  );
  function content() {
    if (diagnostics) {
      if (!tree?.issues.length) return <p>当前源码没有语法诊断。</p>;
      return tree.issues.map((issue, i) => (
        <button className="hit bad" key={i} onClick={() => onJump(issue)}>
          <TriangleAlert size={14} />
          <span>{issue.message}</span>
          <code>{tree.point(issue.from)}</code>
        </button>
      ));
    }
    if (isRunning(state)) return <p>正在运行…</p>;
    if (state.report?.problem) return <p className="bad">{state.report.problem}</p>;
    if (!hits || !tree) return null;
    if (rewrite)
      return hits.rewritten === null ? (
        <p>没有可应用的改动。</p>
      ) : (
        <Diff original={state.draft.text} rewritten={hits.rewritten} />
      );
    if (!matches.length) return <p>没有匹配当前规则的节点。</p>;
    return (
      <>
        {matches.map(({ row, item }, i) => (
          <button className="hit" key={i} disabled={!item} onClick={() => item && onPick(item)}>
            <Search size={13} />
            <span>{row.kind}</span>
            <em>{item?.sample || item?.kind || ''}</em>
            <code>{item ? tree.point(item.from) : ''}</code>
          </button>
        ))}
        {hits.total > matches.length && <p>显示前 1,000 项。</p>}
      </>
    );
  }
  return (
    <section className="output" aria-label="分析结果">
      <div className="toolbar">
        <div className="doc-label">
          <strong>{diagnostics ? '诊断' : rewrite ? '改写预览' : '匹配结果'}</strong>
          {diagnostics ? (
            <span className="count">{tree?.issues.length ?? 0}</span>
          ) : (
            hits && (
              <>
                {!rewrite && <span className="count">{hits.total}</span>}
                <small>{state.report?.time.toFixed(2)} ms</small>
              </>
            )
          )}
        </div>
        <button className="icon" title="关闭结果" aria-label="关闭结果" onClick={onClose}>
          <X size={16} />
        </button>
      </div>
      <div className="results" aria-live="polite">
        {content()}
      </div>
    </section>
  );
}
