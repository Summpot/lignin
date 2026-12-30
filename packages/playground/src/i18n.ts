import { EditorState } from '@codemirror/state';
import { EditorView } from '@codemirror/view';
import { m } from './paraglide/messages.js';
import { getLocale, type Locale } from './paraglide/runtime.js';

export const localeNames: Record<Locale, string> = { en: 'English', zh: '简体中文' };

export function duration(ms: number) {
  // A browser may round a quick parse down to one clock tick or less.
  const value = Math.round(ms * 100) / 100;
  return value < 0.1
    ? m.below_precision()
    : m.duration({ value: value.toLocaleString(getLocale(), { minimumFractionDigits: 1 }) });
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
