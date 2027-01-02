import {
  Fragment,
  useEffect,
  useLayoutEffect,
  useReducer,
  useRef,
  useState,
  type CSSProperties,
  type PointerEvent,
} from 'react';
import {
  Sun,
  Moon,
  RotateCcw,
  ChevronDown,
  ChevronRight,
  Copy,
  Check,
  Braces,
  Search,
  FileCode2,
  Replace,
  Play,
  Box,
  TriangleAlert,
  CircleCheck,
  X,
  LoaderCircle,
  PanelRight,
  BookOpenText,
  Languages,
} from 'lucide-react';
import Editor, { type EditorHandle } from './Editor';
import GrammarDialog from './GrammarDialog';
import TreeView from './TreeView';
import Results from './Results';
import Timings from './Timings';
import { ancestors, type Item, type Span } from './tree';
import { sample, names, type Lang } from './samples';
import { initialState, isRunning, reduce } from './model';
import { useAnalysis } from './useAnalysis';
import { getLocale, locales, setLocale, type Locale } from './paraglide/runtime.js';
import { m } from './paraglide/messages.js';
import { localeNames } from './i18n';
import { copyShortcut, copyText, mac } from './clipboard';

const empty: Item[] = [];
type CopyTarget = 'source' | 'tree';

function Divider({
  horizontal = false,
  value,
  change,
}: {
  horizontal?: boolean;
  value: number;
  change: (n: number) => void;
}) {
  const min = horizontal ? 26 : 32,
    max = horizontal ? 76 : 68;
  function set(percent: number) {
    change(Math.max(min, Math.min(max, percent)));
  }
  function move(e: PointerEvent<HTMLDivElement>) {
    const el = e.currentTarget;
    if (!el.hasPointerCapture(e.pointerId)) return;
    const rect = el.parentElement!.getBoundingClientRect();
    set(
      horizontal
        ? ((e.clientY - rect.top) / rect.height) * 100
        : ((e.clientX - rect.left) / rect.width) * 100,
    );
  }
  return (
    <div
      role="separator"
      aria-label={horizontal ? m.resize_rows() : m.resize_columns()}
      aria-orientation={horizontal ? 'horizontal' : 'vertical'}
      aria-valuemin={min}
      aria-valuemax={max}
      aria-valuenow={Math.round(value)}
      tabIndex={0}
      className={horizontal ? 'divider horizontal' : 'divider vertical'}
      onPointerDown={(e) => e.currentTarget.setPointerCapture(e.pointerId)}
      onPointerMove={move}
      onKeyDown={(e) => {
        if (e.key === (horizontal ? 'ArrowDown' : 'ArrowRight')) set(value + 2);
        else if (e.key === (horizontal ? 'ArrowUp' : 'ArrowLeft')) set(value - 2);
        else return;
        e.preventDefault();
      }}
    />
  );
}

export default function App() {
  const [state, dispatch] = useReducer(reduce, 'python' as Lang, initialState);
  const { lang, draft, mode, documentId, report, active, panel, page, job, tokens, error } = state;
  const [locale, setUiLocale] = useState(getLocale);
  const [grammarOpen, setGrammarOpen] = useState(false);
  const [dark, setDark] = useState(() => window.matchMedia('(prefers-color-scheme: dark)').matches);
  const [copied, setCopied] = useState<CopyTarget | null>(null);
  const [copyError, setCopyError] = useState<CopyTarget | null>(null);
  const [left, setLeft] = useState(50);
  const [top, setTop] = useState(58);
  const editor = useRef<EditorHandle>(null);
  const program = draft[mode];
  const ruleMarks = useAnalysis(job, dispatch, program);
  useLayoutEffect(() => {
    document.documentElement.lang = locale === 'zh' ? 'zh-Hans' : locale;
  }, [locale]);
  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(null), 1500);
    return () => clearTimeout(timer);
  }, [copied]);

  const base = sample(lang);
  const tree = report?.tree;
  const selected = tree?.items[active];
  const trail = tree ? ancestors(tree.items, active).slice(-4) : [];
  const issueCount = tree?.issues.length ?? 0;
  const rewrite = mode === 'rewrite';
  const running = isRunning(state);
  const themeLabel = dark ? m.light() : m.dark();
  const grammarLabel = m.view_grammar({ language: names[lang] });
  const issueLabel = m.issue_count({ count: issueCount });

  function changeLocale(next: Locale) {
    setLocale(next, { reload: false });
    setUiLocale(next);
  }
  function open(language: Lang) {
    setCopied(null);
    setCopyError(null);
    dispatch({ type: 'open', lang: language });
  }
  function pick(item: Item, focus = false) {
    if (job) return;
    dispatch({ type: 'select', span: item, node: item.id });
    // Tree navigation uses the node mark. A result jump selects editable text.
    editor.current?.reveal(item, { cursorOnly: !focus, focus });
    if (window.matchMedia('(max-width: 760px)').matches) dispatch({ type: 'page', page: 'source' });
  }
  function jump(span: Span) {
    if (job) return;
    dispatch({ type: 'select', span });
    editor.current?.reveal(span, { cursorOnly: true, focus: true });
    dispatch({ type: 'page', page: 'source' });
  }
  function run() {
    dispatch({ type: running ? 'stop' : 'run' });
  }
  async function copy(target: CopyTarget, text: string) {
    const ok = await copyText(text);
    setCopied(ok ? target : null);
    setCopyError(ok ? null : target);
    if (!ok && target === 'source') {
      editor.current?.reveal({ from: 0, to: draft.text.length }, { focus: true });
    }
  }

  return (
    <div className={dark ? 'shell dark' : 'shell'}>
      <header>
        <div className="brand">
          <svg className="logo" viewBox="0 0 32 32" fill="none" aria-hidden="true">
            <rect width="32" height="32" rx="8" fill="currentColor" />
            <path
              d="M10 7v14a3 3 0 0 0 3 3h10M10 16h6a4 4 0 0 0 4-4V9"
              stroke="#fff"
              strokeWidth="2.1"
              strokeLinecap="round"
            />
            <circle cx="10" cy="7" r="2.45" fill="#fff" />
            <circle cx="20" cy="9" r="2.5" fill="#a2ead0" />
            <circle cx="23" cy="24" r="2.5" fill="#fff" />
          </svg>
          <b>Lignin</b>
          <span className="slash">/</span>
          <span className="subtitle">Playground</span>
        </div>
        <div className="actions">
          <label className="language">
            <Braces size={16} />
            <select
              aria-label={m.language()}
              value={lang}
              onChange={(e) => open(e.currentTarget.value as Lang)}
            >
              {Object.entries(names).map(([id, name]) => (
                <option key={id} value={id}>
                  {name}
                </option>
              ))}
            </select>
            <ChevronDown size={14} />
          </label>
          <button
            className="grammar-open"
            title={grammarLabel + ' (' + lang + '.lig)'}
            aria-label={grammarLabel}
            aria-haspopup="dialog"
            onClick={() => setGrammarOpen(true)}
          >
            <BookOpenText size={16} />
            <span>{m.grammar()}</span>
            <code>.lig</code>
          </button>
          <button className="reset" title={m.reset_hint()} aria-label={m.reset()} onClick={() => open(lang)}>
            <RotateCcw size={15} />
            <span>{m.reset()}</span>
          </button>
          <i className="vsep" />
          <label className="locale" title={m.ui_language()}>
            <Languages size={17} />
            <select
              aria-label={m.ui_language()}
              value={locale}
              onChange={(e) => changeLocale(e.currentTarget.value as Locale)}
            >
              {locales.map((id) => (
                <option key={id} lang={id} value={id}>
                  {localeNames[id]}
                </option>
              ))}
            </select>
            <ChevronDown size={13} />
          </label>
          <button
            className="icon"
            title={themeLabel}
            aria-label={themeLabel}
            onClick={() => setDark((d) => !d)}
          >
            {dark ? <Sun size={18} /> : <Moon size={18} />}
          </button>
        </div>
      </header>
      <nav className="phone">
        <button
          className={page === 'source' ? 'on' : ''}
          aria-pressed={page === 'source'}
          onClick={() => dispatch({ type: 'page', page: 'source' })}
        >
          <FileCode2 size={15} />
          {m.edit()}
        </button>
        <button
          className={page === 'tree' ? 'on' : ''}
          aria-pressed={page === 'tree'}
          onClick={() => dispatch({ type: 'page', page: 'tree' })}
        >
          <PanelRight size={15} />
          {m.tree_results()}
        </button>
      </nav>
      {error && (
        <div className="banner" role="alert">
          {typeof error.message === 'string' ? m[error.message]() : error.message.detail}
          <button onClick={() => dispatch({ type: 'retry' })}>{m.retry()}</button>
        </div>
      )}
      {copyError && (
        <div className="banner" role="alert">
          {copyError === 'tree' ? m.copy_tree_failed() : m.copy_failed({ shortcut: copyShortcut })}
          <button onClick={() => setCopyError(null)}>{m.close()}</button>
        </div>
      )}
      <main style={{ '--left': left + '%', '--top': top + '%' } as CSSProperties}>
        <section className={page === 'source' ? 'left' : 'left hide-narrow'} aria-label={m.editors()}>
          <section className="source" aria-label={m.source()}>
            <div className="toolbar">
              <div className="doc-label">
                <FileCode2 size={16} />
                <strong>{base.name}</strong>
                {draft.text !== base.text && <span className="changed" title={m.edited()} />}
              </div>
              {job ? (
                <span className="processing" role="status" aria-label={m.processing()} title={m.processing()}>
                  <LoaderCircle className="spin" size={14} />
                </span>
              ) : (
                report && <Timings report={report} rewrite={rewrite} />
              )}
              <button
                className={issueCount ? 'diagnostics bad' : 'diagnostics'}
                aria-label={issueLabel}
                title={issueLabel}
                aria-pressed={panel === 'errors'}
                disabled={!tree || !!job}
                onClick={() => dispatch({ type: 'diagnostics' })}
              >
                {issueCount ? <TriangleAlert size={14} /> : <CircleCheck size={14} />}
                {issueCount}
              </button>
              <button
                className="icon"
                title={copied === 'source' ? m.copied() : m.copy_source()}
                aria-label={m.copy_source()}
                onClick={() => copy('source', draft.text)}
              >
                {copied === 'source' ? <Check size={16} /> : <Copy size={16} />}
              </button>
            </div>
            <Editor
              key={documentId}
              ref={editor}
              value={draft.text}
              label={m.source()}
              onChange={(text) => dispatch({ type: 'source', text })}
              onSelect={(span) => dispatch({ type: 'select', span })}
              marks={tree?.marks}
              issues={tree?.issues}
              highlight={job ? undefined : selected}
              onRun={run}
            />
          </section>
          <Divider horizontal value={top} change={setTop} />
          <section className="query" aria-label={m.rules()}>
            <div className="toolbar">
              <div className="tabs">
                <button
                  className={rewrite ? '' : 'on'}
                  aria-pressed={!rewrite}
                  onClick={() => dispatch({ type: 'mode', mode: 'query' })}
                >
                  <Search size={15} />
                  {m.query()}
                </button>
                <button
                  className={rewrite ? 'on' : ''}
                  aria-pressed={rewrite}
                  onClick={() => dispatch({ type: 'mode', mode: 'rewrite' })}
                >
                  <Replace size={16} />
                  {m.rewrite()}
                </button>
              </div>
              <button
                className="run"
                disabled={!program.trim()}
                title={mac ? '⌘ + Enter' : 'Ctrl + Enter'}
                onClick={run}
              >
                {running ? (
                  <>
                    <X size={14} />
                    {m.stop()}
                  </>
                ) : (
                  <>
                    <Play fill="currentColor" size={13} />
                    {rewrite ? m.run_rewrite() : m.run_query()}
                    <kbd>{mac ? '⌘' : 'Ctrl'} ↵</kbd>
                  </>
                )}
              </button>
            </div>
            <Editor
              key={documentId + mode}
              value={program}
              label={rewrite ? m.rewrite_rule() : m.query_rule()}
              isQuery
              marks={ruleMarks}
              onChange={(text) => dispatch({ type: 'rule', text })}
              onRun={run}
            />
          </section>
        </section>
        <Divider value={left} change={setLeft} />
        <section className={page === 'tree' ? 'right' : 'right hide-narrow'} aria-label={m.tree_results()}>
          <TreeView
            key={documentId}
            failed={!!error}
            items={tree?.items ?? empty}
            active={active}
            onPick={pick}
            copied={copied === 'tree'}
            onCopy={job ? undefined : (text) => copy('tree', text)}
            tokens={tokens}
            onTokens={(value) => dispatch({ type: 'tokens', value })}
          />
          {tree && selected && (
            <div className="crumbs" aria-label={m.path()}>
              <Box size={14} />
              {trail.map((id, i) => (
                <Fragment key={id}>
                  {i > 0 && <ChevronRight size={12} />}
                  <button className={id === active ? 'chosen' : ''} onClick={() => pick(tree.items[id])}>
                    {tree.items[id].kind}
                  </button>
                </Fragment>
              ))}
            </div>
          )}
          {panel && (
            <Results
              state={state}
              onPick={(item) => pick(item, true)}
              onJump={jump}
              onClose={() => dispatch({ type: 'close' })}
            />
          )}
        </section>
      </main>
      {grammarOpen && (
        <GrammarDialog lang={lang} kind={selected?.kind} onClose={() => setGrammarOpen(false)} />
      )}
    </div>
  );
}
