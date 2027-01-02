import { useImperativeHandle, useLayoutEffect, useRef, type Ref } from 'react';
import { EditorState, StateEffect, StateField, Annotation, Compartment } from '@codemirror/state';
import {
  EditorView,
  keymap,
  lineNumbers,
  highlightActiveLine,
  highlightActiveLineGutter,
  drawSelection,
  Decoration,
  type DecorationSet,
} from '@codemirror/view';
import { history, defaultKeymap, historyKeymap, indentWithTab } from '@codemirror/commands';
import { searchKeymap, highlightSelectionMatches } from '@codemirror/search';
import { bracketMatching, indentUnit } from '@codemirror/language';
import { setDiagnostics } from '@codemirror/lint';
import type { Mark, Span, Issue } from './tree';
import { theme, decorations } from './highlight';
import { editorLanguage } from './i18n';

export type EditorHandle = {
  reveal: (span: Span, options?: { cursorOnly?: boolean; focus?: boolean }) => void;
};

type EditorProps = {
  ref?: Ref<EditorHandle>;
  value: string;
  label: string;
  isQuery?: boolean;
  onSelect?: (span: Span) => void;
  marks?: Mark[];
  issues?: Issue[];
  highlight?: Span;
  onChange: (text: string) => void;
  onRun: () => void;
};

const fromTree = Annotation.define<boolean>();
const language = new Compartment();
// Moving the caret should never rebuild the syntax highlighting for a large file.
function layer() {
  const update = StateEffect.define<DecorationSet>();
  const field = StateField.define<DecorationSet>({
    create: () => Decoration.none,
    update(previous, transaction) {
      for (const effect of transaction.effects) if (effect.is(update)) return effect.value;
      return previous.map(transaction.changes);
    },
    provide: (f) => EditorView.decorations.from(f),
  });
  return { update, field };
}
const syntax = layer(),
  current = layer();

export default function Editor(props: EditorProps) {
  const { ref, label, isQuery, marks, highlight, issues } = props;
  const host = useRef<HTMLDivElement>(null);
  const view = useRef<EditorView | null>(null);
  const callbacks = useRef(props);
  useLayoutEffect(() => {
    callbacks.current = props;
  });

  // The parent changes the key when switching documents. Ordinary renders keep
  // the existing EditorView, selection, undo stack and IME composition.
  useLayoutEffect(() => {
    const editor = new EditorView({
      parent: host.current!,
      state: EditorState.create({
        doc: callbacks.current.value,
        extensions: [
          lineNumbers(),
          history(),
          highlightActiveLineGutter(),
          drawSelection(),
          // The selection layer sits behind the line and span decorations.
          EditorView.editorAttributes.compute(['selection'], ({ selection }) => ({
            class: selection.ranges.some((range) => !range.empty) ? 'cm-hasSelection' : '',
          })),
          bracketMatching(),
          highlightActiveLine(),
          highlightSelectionMatches(),
          EditorView.lineWrapping,
          EditorState.tabSize.of(4),
          indentUnit.of(isQuery ? '  ' : '    '),
          theme,
          syntax.field,
          current.field,
          language.of(editorLanguage(callbacks.current.label)),
          EditorView.contentAttributes.of({ spellcheck: 'false', autocapitalize: 'off' }),
          keymap.of([
            {
              key: 'Mod-Enter',
              run: () => {
                callbacks.current.onRun();
                return true;
              },
            },
            indentWithTab,
            ...defaultKeymap,
            ...historyKeymap,
            ...searchKeymap,
          ]),
          EditorView.updateListener.of((u) => {
            if (u.docChanged) callbacks.current.onChange(u.state.doc.toString());
            if ((u.selectionSet || u.docChanged) && !u.transactions.some((t) => t.annotation(fromTree))) {
              const { from, to } = u.state.selection.main;
              callbacks.current.onSelect?.({ from, to });
            }
          }),
        ],
      }),
    });
    view.current = editor;
    return () => {
      view.current = null;
      editor.destroy();
    };
  }, [isQuery]);

  // Reconfigure phrases in-place so switching locale keeps undo and selection.
  useLayoutEffect(() => {
    const editor = view.current!;
    if (editor.contentDOM.getAttribute('aria-label') !== label) {
      editor.dispatch({ effects: [language.reconfigure(editorLanguage(label)), editor.scrollSnapshot()] });
    }
  }, [label]);

  useLayoutEffect(() => {
    const editor = view.current!;
    editor.dispatch({ effects: syntax.update.of(decorations(editor.state, marks ?? [])) });
  }, [marks]);

  useLayoutEffect(() => {
    const editor = view.current!;
    const selected =
      highlight && highlight.to > highlight.from && highlight.to <= editor.state.doc.length
        ? Decoration.set([Decoration.mark({ class: 'cm-tree-span' }).range(highlight.from, highlight.to)])
        : Decoration.none;
    editor.dispatch({ effects: current.update.of(selected) });
  }, [highlight]);

  useLayoutEffect(() => {
    if (isQuery) return;
    const editor = view.current!;
    editor.dispatch(
      setDiagnostics(
        editor.state,
        (issues ?? [])
          .filter((i) => i.to <= editor.state.doc.length)
          .map(({ from, to, message }) => ({ from, to, message, severity: 'error', source: 'Lignin' })),
      ),
    );
  }, [issues, isQuery]);

  useImperativeHandle(
    ref,
    () => ({
      reveal(span, { cursorOnly, focus } = {}) {
        const editor = view.current;
        if (!editor || span.to > editor.state.doc.length) return;
        editor.dispatch({
          selection: { anchor: span.from, head: cursorOnly ? span.from : span.to },
          annotations: fromTree.of(true),
          effects: EditorView.scrollIntoView(span.from, { y: 'nearest', yMargin: 24 }),
        });
        // Sync the browser selection immediately when jumping from a result.
        // Tree navigation keeps focus on the tree for the next arrow key.
        if (focus) editor.focus();
      },
    }),
    [],
  );

  return <div className={isQuery ? 'editor ligq' : 'editor'} ref={host} />;
}
