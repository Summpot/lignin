import { useEffect, useRef, useState, type Dispatch } from 'react';
import { makeTree, marksFor, positions, type Highlight, type Mark, type Raw } from './tree';
import type { Action, Failure, Job, Report } from './model';

declare global {
  interface Window {
    __ligninWorker?: string;
  }
}

type Reply = { id: number } & ({ error: Failure } | (Omit<Report, 'tree' | 'mapMs'> & { tree: Raw }));

export function startWorker() {
  return window.__ligninWorker
    ? new Worker(window.__ligninWorker)
    : new Worker(new URL('worker.js', document.baseURI).href, { type: 'module' });
}

export function useAnalysis(job: Job | null, dispatch: Dispatch<Action>, rule: string) {
  const worker = useRef<Worker | null>(null);
  const version = useRef(0);
  const [colored, setColored] = useState<{ rule: string; marks: Mark[] }>();

  useEffect(
    () => () => {
      worker.current?.terminate();
      worker.current = null;
    },
    [],
  );

  useEffect(() => {
    if (!job) return;
    const id = ++version.current;
    let sent = false,
      finished = false;
    let watchdog: number | undefined;
    function discard() {
      worker.current?.terminate();
      worker.current = null;
    }
    const fail = (message: Failure) => {
      finished = true;
      clearTimeout(watchdog);
      discard();
      dispatch({ type: 'failed', job, message });
    };
    // Delay even the initial request until after setup. StrictMode's cleanup
    // can then cancel it before starting a duplicate worker in development.
    const timer = window.setTimeout(() => {
      try {
        const engine = (worker.current ??= startWorker());
        engine.onmessage = ({ data }: MessageEvent<Reply>) => {
          if (data.id !== id) return;
          finished = true;
          clearTimeout(watchdog);
          if ('error' in data) {
            fail(data.error);
            return;
          }
          try {
            const start = performance.now();
            const tree = makeTree(data.tree, job.source);
            const mapMs = performance.now() - start;
            dispatch({ type: 'done', job, report: { ...data, tree, mapMs } });
          } catch (error) {
            fail({ detail: String(error) });
          }
        };
        engine.onerror = () => fail('engine_error');
        engine.onmessageerror = () => fail('engine_result');
        engine.postMessage({ id, source: job.source, language: job.language, program: job.program });
        sent = true;
        watchdog = window.setTimeout(() => fail('timeout'), 12000);
      } catch (error) {
        fail({ detail: String(error) });
      }
    }, job.delay);
    return () => {
      clearTimeout(timer);
      clearTimeout(watchdog);
      if (worker.current) {
        worker.current.onmessage = null;
        worker.current.onerror = null;
        worker.current.onmessageerror = null;
      }
      // A running Wasm query is synchronous. Terminate it on cancellation,
      // but retain the module cache across normal parsing and completed jobs.
      if (sent && !finished && job.program !== null) discard();
    };
  }, [job, dispatch]);

  useEffect(() => {
    const engine = worker.current;
    if (job || !engine || colored?.rule === rule) return;
    const ruleId = ++version.current;
    function receive({ data }: MessageEvent<{ ruleId: number; highlights: Highlight[] }>) {
      if (data.ruleId !== ruleId) return;
      const marks = data.highlights.length ? marksFor(data.highlights, positions(rule).at) : [];
      setColored({ rule, marks });
    }
    engine.addEventListener('message', receive);
    engine.postMessage({ rule, ruleId });
    return () => engine.removeEventListener('message', receive);
  }, [job, rule, colored]);
  return colored?.rule === rule ? colored.marks : undefined;
}
