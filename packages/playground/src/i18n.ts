import { EditorState } from '@codemirror/state';
import { EditorView } from '@codemirror/view';
import { m } from './paraglide/messages.js';
import { getLocale, type Locale } from './paraglide/runtime.js';

export const localeNames: Record<Locale, string> = { en: 'English', zh: '简体中文' };

const formats = new Map<Locale, Intl.NumberFormat>();

export function duration(ms: number) {
  // Equal timestamps tell us only that the operation was shorter than a clock tick.
  if (ms === 0) return m.below_precision();
  const locale = getLocale();
  if (!formats.has(locale)) formats.set(locale, new Intl.NumberFormat(locale, { maximumFractionDigits: 3 }));
  const format = formats.get(locale)!;
  const us = Math.round(ms * 1000);
  if (us < 1000) return m.duration({ value: us ? format.format(us) : '<1', unit: 'μs' });
  if (us < 1_000_000) return m.duration({ value: format.format(us / 1000), unit: 'ms' });
  return m.duration({ value: format.format(us / 1_000_000), unit: 's' });
}

export function editorLanguage(label: string) {
  return [
    EditorView.contentAttributes.of({ 'aria-label': label }),
    EditorState.phrases.of({
      Find: m.find(),
      Replace: m.replace(),
      next: m.find_next(),
      previous: m.find_previous(),
      all: m.find_all(),
      'match case': m.match_case(),
      regexp: m.regexp(),
      'by word': m.by_word(),
      replace: m.replace(),
      'replace all': m.replace_all(),
      close: m.close(),
      'Go to line': m.go_to_line(),
      go: m.go_to(),
      'current match': m.current_match(),
      'on line': m.on_line(),
      'replaced match on line $': m.replaced_line(),
      'replaced $ matches': m.replaced_count(),
      'Selection deleted': m.selection_deleted(),
      Diagnostics: m.diagnostics(),
      'No diagnostics': m.no_diagnostics(),
      '$ unchanged lines': m.unchanged_lines(),
      '$ more lines': m.more_lines(),
    }),
  ];
}
