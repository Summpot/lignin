import { defineConfig } from '@inlang/paraglide-js';

export default defineConfig({
  outdir: './src/paraglide',
  strategy: ['globalVariable', 'localStorage', 'preferredLanguage', 'baseLocale'],
  localStorageKey: 'lignin.locale',
  emitTsDeclarations: true,
  outputStructure: 'locale-modules',
});
