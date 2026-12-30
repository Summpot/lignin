import {
  Fragment,
  useEffect,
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
  ShieldCheck,
  LoaderCircle,
  PanelRight,
} from 'lucide-react';
import Editor, { type EditorHandle } from './Editor';
import TreeView from './TreeView';
import Results from './Results';
import { ancestors, type Item, type Span } from './tree';
import { sample, names, type Lang } from './samples';
import { initialState, isRunning, reduce } from './model';
import { useAnalysis } from './useAnalysis';

const empty: Item[] = [];
const mac = /Mac|iPhone|iPad/.test(navigator.platform);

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
      aria-label={horizontal ? '调整上下编辑区' : '调整左右区域'}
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
  const [dark, setDark] = useState(() => window.matchMedia('(prefers-color-scheme: dark)').matches);
  const [copied, setCopied] = useState(false);
  const [copyError, setCopyError] = useState(false);
  const [left, setLeft] = useState(50);
  const [top, setTop] = useState(58);
  const editor = useRef<EditorHandle>(null);
  const program = draft[mode];
  const ruleMarks = useAnalysis(job, dispatch, program);
  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1500);
    return () => clearTimeout(timer);
  }, [copied]);

  const base = sample(lang);
  const tree = report?.tree;
  const selected = tree?.items[active];
  const trail = tree ? ancestors(tree.items, active).slice(-4) : [];
  const issueCount = tree?.issues.length ?? 0;
  const rewrite = mode === 'rewrite';
  const running = isRunning(state);

  function open(language: Lang) {
    setCopied(false);
    setCopyError(false);
    dispatch({ type: 'open', lang: language });
  }
  function pick(item: Item) {
    if (job) return;
    dispatch({ type: 'select', span: item, node: item.id });
    editor.current?.reveal(item);
    if (window.matchMedia('(max-width: 760px)').matches) dispatch({ type: 'page', page: 'source' });
  }
  function jump(span: Span) {
    if (job) return;
    dispatch({ type: 'select', span });
    editor.current?.reveal(span, true);
    dispatch({ type: 'page', page: 'source' });
  }
  function run() {
    dispatch({ type: running ? 'stop' : 'run' });
  }
  async function copy() {
    try {
      await navigator.clipboard.writeText(draft.text);
      setCopied(true);
      setCopyError(false);
    } catch {
      editor.current?.reveal({ from: 0, to: draft.text.length });
      setCopyError(true);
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
            <select aria-label="选择语言" value={lang} onChange={(e) => open(e.currentTarget.value as Lang)}>
              {Object.entries(names).map(([id, name]) => (
                <option key={id} value={id}>
                  {name}
                </option>
              ))}
            </select>
            <ChevronDown size={14} />
          </label>
          <button
            className="reset"
            title="恢复当前语言的示例"
            aria-label="重置示例"
            onClick={() => open(lang)}
          >
            <RotateCcw size={15} />
            <span>重置示例</span>
          </button>
          <i className="vsep" />
          <button className="icon" title="切换配色" aria-label="切换配色" onClick={() => setDark((d) => !d)}>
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
          编辑
        </button>
        <button
          className={page === 'tree' ? 'on' : ''}
          aria-pressed={page === 'tree'}
          onClick={() => dispatch({ type: 'page', page: 'tree' })}
        >
          <PanelRight size={15} />
          语法树和结果
        </button>
      </nav>
      {error && (
        <div className="banner" role="alert">
          {error.message}
          <button onClick={() => dispatch({ type: 'retry' })}>重试</button>
        </div>
      )}
      {copyError && (
        <div className="banner" role="alert">
          浏览器未允许复制。已选中源码，可按 {mac ? '⌘' : 'Ctrl'}+C。
          <button onClick={() => setCopyError(false)}>关闭</button>
        </div>
      )}
      <main style={{ '--left': left + '%', '--top': top + '%' } as CSSProperties}>
        <section className={page === 'source' ? 'left' : 'left hide-narrow'} aria-label="编辑区">
          <section className="source" aria-label="源码">
            <div className="toolbar">
              <div className="doc-label">
                <FileCode2 size={16} />
                <strong>{base.name}</strong>
                {draft.text !== base.text && <span className="changed" title="已编辑" />}
              </div>
              <button className="icon" title="复制源码" aria-label="复制源码" onClick={copy}>
                {copied ? <Check size={16} /> : <Copy size={16} />}
              </button>
            </div>
            <Editor
              key={documentId}
              ref={editor}
              value={draft.text}
              label="源码"
              onChange={(text) => dispatch({ type: 'source', text })}
              onSelect={(span) => dispatch({ type: 'select', span })}
              marks={tree?.marks}
              issues={tree?.issues}
              highlight={job ? undefined : selected}
              onRun={run}
            />
          </section>
          <Divider horizontal value={top} change={setTop} />
          <section className="query" aria-label="查询和改写">
            <div className="toolbar">
              <div className="tabs">
                <button
                  className={rewrite ? '' : 'on'}
                  aria-pressed={!rewrite}
                  onClick={() => dispatch({ type: 'mode', mode: 'query' })}
                >
                  <Search size={15} />
                  查询
                </button>
                <button
                  className={rewrite ? 'on' : ''}
                  aria-pressed={rewrite}
                  onClick={() => dispatch({ type: 'mode', mode: 'rewrite' })}
                >
                  <Replace size={16} />
                  改写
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
                    停止
                  </>
                ) : (
                  <>
                    <Play fill="currentColor" size={13} />
                    {rewrite ? '预览改写' : '运行查询'}
                    <kbd>{mac ? '⌘' : 'Ctrl'} ↵</kbd>
                  </>
                )}
              </button>
            </div>
            <Editor
              key={documentId + mode}
              value={program}
              label={rewrite ? '改写规则' : '查询规则'}
              isQuery
              marks={ruleMarks}
              onChange={(text) => dispatch({ type: 'rule', text })}
              onRun={run}
            />
          </section>
        </section>
        <Divider value={left} change={setLeft} />
        <section className={page === 'tree' ? 'right' : 'right hide-narrow'} aria-label="树和结果">
          <TreeView
            key={documentId}
            failed={!!error}
            items={tree?.items ?? empty}
            active={active}
            onPick={pick}
            tokens={tokens}
            onTokens={(value) => dispatch({ type: 'tokens', value })}
          />
          {tree && selected && (
            <div className="crumbs" aria-label="当前节点路径">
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
            <Results state={state} onPick={pick} onJump={jump} onClose={() => dispatch({ type: 'close' })} />
          )}
        </section>
      </main>
      <footer>
        <div>
          <span className="status" role="status">
            {job ? (
              <>
                <LoaderCircle className="spin" size={14} />
                处理中
              </>
            ) : error ? (
              '分析失败'
            ) : (
              <>
                <span className="led" />
                {report?.analysis ? '工作区' : '本地解析'}
              </>
            )}
          </span>
          <span title="解析并生成语法树和高亮所用的时间">{(report?.ms ?? 0).toFixed(2)} ms</span>
          <button className={issueCount ? 'bad' : ''} onClick={() => dispatch({ type: 'diagnostics' })}>
            {issueCount ? <TriangleAlert size={13} /> : <CircleCheck size={13} />}
            {issueCount} 条诊断
          </button>
        </div>
        <div>
          <span className="desktop">UTF-8</span>
          <span className="desktop">Wasm</span>
          <span>
            <ShieldCheck size={13} />
            源码仅在本地处理
          </span>
        </div>
      </footer>
    </div>
  );
}
