import { useLayoutEffect, useMemo, useRef } from 'react';
import { unifiedMergeView } from '@codemirror/merge';
import { EditorState } from '@codemirror/state';
import { EditorView } from '@codemirror/view';
import { Search, TriangleAlert, X } from 'lucide-react';
import { isRunning, type State } from './model';
import type { Item, Span } from './tree';
import { m } from './paraglide/messages.js';
import { duration, editorLanguage } from './i18n';

type Props = {
  state: State;
  onPick: (item: Item) => void;
  onJump: (span: Span) => void;
  onClose: () => void;
};
function Diff({ original, rewritten }: { original: string; rewritten: string }) {
  const host = useRef<HTMLDivElement>(null);
  const label = m.diff();
  useLayoutEffect(() => {
    const editor = new EditorView({
      parent: host.current!,
      doc: rewritten,
      extensions: [
        EditorState.readOnly.of(true),
        EditorView.editable.of(false),
        EditorView.lineWrapping,
        EditorView.contentAttributes.of({ tabindex: '0' }),
        editorLanguage(label),
        unifiedMergeView({
          original,
          mergeControls: false,
          syntaxHighlightDeletions: false,
          collapseUnchanged: { margin: 2, minSize: 3 },
        }),
      ],
    });
    return () => editor.destroy();
  }, [original, rewritten, label]);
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
      if (!tree?.issues.length) return <p>{m.no_diagnostics()}</p>;
      return tree.issues.map((issue, i) => (
        <button className="hit bad" key={i} onClick={() => onJump(issue)}>
          <TriangleAlert size={14} />
          <span>{issue.message}</span>
          <code>{tree.point(issue.from)}</code>
        </button>
      ));
    }
    if (isRunning(state)) return <p>{m.running()}</p>;
    if (state.report?.problem) return <p className="bad">{state.report.problem}</p>;
    if (!hits || !tree) return null;
    if (rewrite)
      return hits.rewritten === null ? (
        <p>{m.no_changes()}</p>
      ) : (
        <Diff original={state.draft.text} rewritten={hits.rewritten} />
      );
    if (!matches.length) return <p>{m.no_matches()}</p>;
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
        {hits.total > matches.length && <p>{m.truncated()}</p>}
      </>
    );
  }
  return (
    <section className="output" aria-label={m.results()}>
      <div className="toolbar">
        <div className="doc-label">
          <strong>{diagnostics ? m.diagnostics() : rewrite ? m.preview() : m.matches()}</strong>
          {diagnostics ? (
            <span className="count">{tree?.issues.length ?? 0}</span>
          ) : (
            hits &&
            state.report && (
              <>
                {!rewrite && <span className="count">{hits.total}</span>}
                {state.report.queryMs !== null && <small>{duration(state.report.queryMs)}</small>}
              </>
            )
          )}
        </div>
        <button className="icon" title={m.close_results()} aria-label={m.close_results()} onClick={onClose}>
          <X size={16} />
        </button>
      </div>
      <div className="results" aria-live="polite">
        {content()}
      </div>
    </section>
  );
}
