import { defineConfig } from 'vite';
import { paraglideVitePlugin } from '@inlang/paraglide-js';
import react from '@vitejs/plugin-react';
import { appendFileSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

// Match the Pages time resolution in development, including the analysis worker.
const headers = {
  'Cross-Origin-Opener-Policy': 'same-origin',
  'Cross-Origin-Embedder-Policy': 'require-corp',
};

export default defineConfig({
  plugins: [
    paraglideVitePlugin({ project: './project.inlang' }),
    react(),
    {
      name: 'include-font-licenses',
      apply: 'build',
      writeBundle({ dir }) {
        for (const font of ['inter', 'jetbrains-mono']) {
          const license = readFileSync(join('node_modules/@fontsource-variable', font, 'LICENSE'), 'utf8');
          appendFileSync(join(dir!, 'THIRD_PARTY.txt'), '\n\n## ' + font + '\n\n' + license);
        }
      },
    },
  ],
  base: './',
  build: {
    target: 'es2022',
    assetsInlineLimit: 100000,
    chunkSizeWarningLimit: 650,
    license: { fileName: 'THIRD_PARTY.txt' },
  },
  server: { host: '127.0.0.1', headers },
  preview: { headers },
});
