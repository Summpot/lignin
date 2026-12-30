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
      hint: reused ? m.reused_hint() : m.parse_hint(),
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
    hint: ms === 0 ? hint + ' ' + m.precision_hint() : hint,
    value: ms === null ? m.reused() : duration(ms),
    share: ms && total ? (ms / total) * 100 : 0,
  }));
  return (
    <>
      <div className="timing-legend" role="group" aria-label={m.timing()}>
        {parts.map(({ id, name, value, hint }) => (
          <span key={id} data-stage={id} title={hint}>
            <span className="stage-name">{name}</span>
            <b>{value}</b>
          </span>
        ))}
      </div>
      <div className="timing-bar" aria-hidden="true">
        {parts.map(({ id, name, value, share }) => (
          <span
            key={id}
            data-stage={id}
            style={{ width: share + '%' }}
            title={name + ' ' + value + ' · ' + (share < 1 ? '<1' : Math.round(share)) + '%'}
          />
        ))}
      </div>
      <span className="timing-total" title={m.total_hint()}>
        {m.total()} <b>{duration(total)}</b>
      </span>
    </>
  );
}
