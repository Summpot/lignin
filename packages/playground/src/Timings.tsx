import { useEffect, useId, useRef, useState } from 'react';
import type { Report } from './model';
import { duration } from './i18n';
import { m } from './paraglide/messages.js';

export default function Timings({ report, rewrite }: { report: Report; rewrite: boolean }) {
  const { parseMs, reused, inspectMs, queryMs, mapMs } = report;
  const stages = [
    {
      id: 'parse',
      name: m.parse(),
      ms: reused ? null : parseMs,
      hint: reused ? m.reused_hint({ duration: duration(parseMs) }) : m.parse_hint(),
    },
    { id: 'inspect', name: m.inspect(), ms: inspectMs, hint: m.inspect_hint() },
  ];
  if (queryMs !== null) {
    stages.push({
      id: 'query',
      name: rewrite ? m.rewrite() : m.query(),
      ms: queryMs,
      hint: rewrite ? m.rewrite_hint() : m.query_hint(),
    });
  }
  stages.push({ id: 'map', name: m.mapping(), ms: mapMs, hint: m.mapping_hint() });
  const total = stages.reduce((sum, stage) => sum + (stage.ms ?? 0), 0);
  const parts = stages.map(({ id, name, ms, hint }) => ({
    id,
    name,
    hint: ms === 0 ? m.precision_hint() : hint,
    value: ms === null ? m.reused() : duration(ms),
    share: ms && total ? (ms / total) * 100 : 0,
  }));
  const bar = useRef<HTMLDivElement>(null);
  const tipId = useId();
  const [active, setActive] = useState<string | null>(null);
  const selected = parts.find((stage) => stage.id === active);
  useEffect(() => {
    if (!active) return;
    function dismiss(event: PointerEvent | KeyboardEvent) {
      if ('key' in event ? event.key === 'Escape' : !bar.current?.contains(event.target as Node))
        setActive(null);
    }
    document.addEventListener('keydown', dismiss);
    document.addEventListener('pointerdown', dismiss);
    return () => {
      document.removeEventListener('keydown', dismiss);
      document.removeEventListener('pointerdown', dismiss);
    };
  }, [active]);

  return (
    <div
      ref={bar}
      className="timing-bar"
      role="group"
      aria-label={m.timing()}
      onPointerLeave={(event) => {
        if (event.pointerType !== 'touch') setActive(null);
      }}
      onBlur={() => setActive(null)}
    >
      {parts.map(({ id, name, value, share }) => (
        <button
          key={id}
          data-stage={id}
          className={share ? 'stage' : 'stage unmeasured'}
          style={{ flexGrow: total ? share : 1 }}
          aria-label={name + ' ' + value}
          aria-describedby={selected?.id === id ? tipId : undefined}
          onPointerEnter={(event) => {
            if (event.pointerType !== 'touch') setActive(id);
          }}
          onFocus={() => setActive(id)}
          onClick={() => setActive(id)}
        />
      ))}
      {selected && (
        <div id={tipId} role="tooltip" className="timing-tip" data-stage={selected.id}>
          <div className="tip-heading">
            <strong>{selected.name}</strong>
            <b>{selected.value}</b>
          </div>
          <div className="tip-hint">{selected.hint}</div>
          <div className="tip-summary">
            <span>
              {m.total()} {duration(total)}
            </span>
            {selected.share > 0 && (
              <span>{selected.share < 0.1 ? '<0.1' : Math.round(selected.share * 10) / 10}%</span>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
