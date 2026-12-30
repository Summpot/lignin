import { sample, type Lang } from './samples.ts';
import { innermost, type Span, type Tree, type Hits } from './tree.ts';

type Mode = 'query' | 'rewrite';
type Draft = { text: string; query: string; rewrite: string };
export type Job = { language: Lang; source: string; program: string | null; delay: number };
export type Report = {
  tree: Tree;
  result: Hits | null;
  parseMs: number;
  reused: boolean;
  inspectMs: number;
  queryMs: number | null;
  mapMs: number;
  problem: string;
};
export type Failure =
  | 'unsupported'
  | 'source_limit'
  | 'rule_limit'
  | 'engine_error'
  | 'engine_result'
  | 'timeout'
  | { detail: string };
type Page = 'source' | 'tree';
export type State = {
  lang: Lang;
  draft: Draft;
  drafts: Partial<Record<Lang, Draft>>;
  documentId: number;
  mode: Mode;
  tokens: boolean;
  panel: 'results' | 'errors' | null;
  page: Page;
  active: number;
  selection: Span;
  report?: Report;
  job: Job | null;
  error?: { message: Failure; job: Job };
};
export type Action =
  | { type: 'open'; lang: Lang }
  | { type: 'source' | 'rule'; text: string }
  | { type: 'mode'; mode: Mode }
  | { type: 'select'; span: Span; node?: number }
  | { type: 'tokens'; value: boolean }
  | { type: 'page'; page: Page }
  | { type: 'run' | 'stop' | 'retry' | 'close' | 'diagnostics' }
  | { type: 'done'; job: Job; report: Report }
  | { type: 'failed'; job: Job; message: Failure };

function parse(lang: Lang, draft: Draft, delay = 0): Job {
  return { language: lang, source: draft.text, program: null, delay };
}
export function initialState(lang: Lang): State {
  const draft = sample(lang);
  return {
    lang,
    draft,
    drafts: {},
    documentId: 0,
    mode: 'query',
    tokens: false,
    panel: null,
    page: 'source',
    active: -1,
    selection: { from: 0, to: 0 },
    job: parse(lang, draft),
  };
}
export function isRunning(state: State) {
  return state.job?.program != null;
}
function resetResult(state: State): State {
  return {
    ...state,
    panel: null,
    error: undefined,
    job: isRunning(state) || state.error ? parse(state.lang, state.draft) : state.job,
    report: state.report && { ...state.report, problem: '', result: null, queryMs: null },
  };
}
export function reduce(state: State, action: Action): State {
  const { lang, draft, mode, report, active, panel, selection, tokens } = state;
  const items = report?.tree.items;
  switch (action.type) {
    case 'open': {
      const drafts = { ...state.drafts };
      if (action.lang === lang) delete drafts[lang];
      else drafts[lang] = draft;
      const next = drafts[action.lang] ?? sample(action.lang);
      return {
        ...initialState(action.lang),
        documentId: state.documentId + 1,
        mode,
        tokens,
        drafts,
        draft: next,
        job: parse(action.lang, next),
      };
    }
    case 'source': {
      const next = { ...draft, text: action.text };
      return {
        ...resetResult(state),
        draft: next,
        job: parse(lang, next, 85),
        panel: panel === 'errors' ? panel : null,
      };
    }
    case 'rule':
      return { ...resetResult(state), draft: { ...draft, [mode]: action.text } };
    case 'mode':
      return action.mode === mode ? state : { ...resetResult(state), mode: action.mode };
    case 'run':
      return draft[mode].trim()
        ? { ...resetResult(state), panel: 'results', job: { ...parse(lang, draft), program: draft[mode] } }
        : state;
    case 'stop':
      return { ...resetResult(state), job: parse(lang, draft) };
    case 'retry': {
      if (!state.error) return state;
      const job = { ...state.error.job, delay: 0 };
      return { ...resetResult(state), job, panel: job.program === null ? null : 'results' };
    }
    case 'failed':
      return state.job !== action.job
        ? state
        : {
            ...state,
            job: null,
            error: { message: action.message, job: action.job },
            panel: null,
            active: -1,
            report: undefined,
          };
    case 'done': {
      // A newer edit may have replaced this request before React committed the result.
      if (action.job !== state.job) return state;
      const next = action.report;
      const hasResult = next.result !== null || !!next.problem;
      const tree = next.tree;
      const base = !report && sample(lang);
      const focus =
        base && draft.text === base.text ? tree.items.find((n) => n.kind === base.kind) : undefined;
      const previous = items?.[active];
      const sameNode =
        previous &&
        tree.items[active]?.kind === previous.kind &&
        tree.items[active].from === previous.from &&
        tree.items[active].to === previous.to;
      return {
        ...state,
        job: null,
        report: next,
        error: undefined,
        active:
          focus?.id ?? (sameNode ? active : innermost(tree.items, selection.from, selection.to, tokens)),
        selection: focus ? { from: focus.from, to: focus.to } : selection,
        panel: hasResult ? 'results' : panel === 'errors' && tree.issues.length ? 'errors' : null,
        page: hasResult ? 'tree' : state.page,
      };
    }
    case 'select': {
      const { from, to } = action.span;
      const id = state.job || !items ? -1 : (action.node ?? innermost(items, from, to, tokens));
      return { ...state, active: id, selection: { from, to } };
    }
    case 'tokens': {
      const node = items?.[active];
      return { ...state, tokens: action.value, active: !action.value && node?.token ? node.parent : active };
    }
    case 'close':
      return { ...state, panel: null };
    case 'diagnostics':
      return { ...state, panel: panel === 'errors' ? null : 'errors', page: 'tree' };
    case 'page':
      return { ...state, page: action.page };
  }
}
