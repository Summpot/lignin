import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { BookOpenText, Crosshair, Download, LoaderCircle, LockKeyhole, Search, X } from 'lucide-react';
import GrammarSource from './GrammarSource';
import { m } from './paraglide/messages.js';
import { names, type Lang } from './samples';
import { marksFor, positions, type Highlight, type Span } from './tree';
import { startWorker } from './useAnalysis';

type Grammar = {
  id: Lang;
  source: string;
  highlights: Highlight[];
  target?: Span & { declaration: boolean };
};

function prepare(file: Grammar) {
  const text = file.source.replace(/\r\n?/g, '\n');
  const { at } = positions(text);
  const target = file.target;
  return {
    id: file.id,
    source: file.source,
    text,
    marks: marksFor(file.highlights, at),
    target: target && { ...target, from: at(target.from), to: at(target.to) },
  };
}

function download(name: string, text: string) {
  const url = URL.createObjectURL(new Blob([text], { type: 'text/plain;charset=utf-8' }));
  const link = document.createElement('a');
  link.href = url;
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

type Props = { lang: Lang; kind?: string; onClose: () => void };

export default function GrammarDialog({ lang, kind, onClose }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const [files, setFiles] = useState<ReturnType<typeof prepare>[]>([]);
  const [failed, setFailed] = useState(false);
  const [view, setView] = useState<{ id: Lang; highlight?: Span; searching?: boolean }>({ id: lang });
  const file = files.find((f) => f.id === view.id);
  const match = files.find((f) => f.target?.declaration) ?? files.find((f) => f.target);
  const target = match?.target;
  const name = view.id + '.lig';

  useLayoutEffect(() => {
    const el = dialog.current!;
    el.showModal();
    return () => el.close();
  }, []);

  useEffect(() => {
    if (failed || files.length) return;
    let worker: Worker | undefined;
    const fail = () => setFailed(true);
    const start = setTimeout(() => {
      try {
        worker = startWorker();
        worker.onerror = worker.onmessageerror = fail;
        worker.onmessage = ({ data }: MessageEvent<{ files?: Grammar[] }>) => {
          if (!data.files?.length) return fail();
          setFiles(data.files.map(prepare));
        };
        worker.postMessage({ grammar: lang, kind });
      } catch {
        fail();
      }
    }, 0);
    const watchdog = setTimeout(fail, 12000);
    return () => {
      clearTimeout(start);
      clearTimeout(watchdog);
      worker?.terminate();
    };
  }, [lang, kind, failed, files.length]);

  function find() {
    if (search.current) search.current.select();
    else setView({ id: view.id, searching: true });
  }
  function closeSearch() {
    setView({ id: view.id });
    dialog.current?.querySelector<HTMLElement>('.grammar-source')?.focus({ preventScroll: true });
  }

  return (
    <dialog
      className="grammar"
      aria-labelledby="grammar-title"
      ref={dialog}
      onCancel={onClose}
      onKeyDown={(event) => {
        if (file && !event.defaultPrevented && (event.ctrlKey || event.metaKey) && event.key === 'f') {
          event.preventDefault();
          find();
        } else if (event.key === 'Escape' && view.searching) {
          event.preventDefault();
          closeSearch();
        }
      }}
      onClick={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div className="grammar-body">
        <div className="toolbar">
          <div className="doc-label">
            <BookOpenText size={17} />
            <strong id="grammar-title">{m.grammar_title({ language: names[lang] })}</strong>
            <span className="readonly">
              <LockKeyhole size={12} />
              {m.read_only()}
            </span>
          </div>
          <div className="grammar-actions">
            <button
              className="icon"
              disabled={!file}
              title={m.find_grammar()}
              aria-label={m.find_grammar()}
              onClick={find}
            >
              <Search size={16} />
            </button>
            <button
              className="icon"
              disabled={!file}
              title={m.download({ file: name })}
              aria-label={m.download({ file: name })}
              onClick={() => file && download(name, file.source)}
            >
              <Download size={16} />
            </button>
            <i className="vsep" />
            <button className="icon" title={m.close()} aria-label={m.close()} onClick={onClose}>
              <X size={18} />
            </button>
          </div>
        </div>
        {file ? (
          <>
            <div className="grammar-nav">
              <div className="tabs">
                {files.map(({ id }) => (
                  <button
                    key={id}
                    className={id === view.id ? 'on' : ''}
                    aria-pressed={id === view.id}
                    onClick={() => setView({ id })}
                  >
                    {id}.lig
                  </button>
                ))}
              </div>
              {kind && match && target && (
                <button
                  className="locate"
                  title={m.locate({ kind })}
                  onClick={() => setView({ id: match.id, highlight: { ...target } })}
                >
                  <Crosshair size={14} />
                  <span>{m.locate({ kind })}</span>
                </button>
              )}
            </div>
            <GrammarSource
              key={file.id}
              label={m.grammar_source({ file: name })}
              text={file.text}
              marks={file.marks}
              highlight={view.highlight}
              search={view.searching ? search : undefined}
              onCloseSearch={closeSearch}
            />
          </>
        ) : failed ? (
          <div className="banner" role="alert">
            {m.grammar_error({ file: name })}
            <button onClick={() => setFailed(false)}>{m.retry()}</button>
          </div>
        ) : (
          <div className="grammar-loading" role="status">
            <LoaderCircle className="spin" size={16} />
            {m.grammar_loading()}
          </div>
        )}
      </div>
    </dialog>
  );
}
