import { defineConfig } from '@playwright/test';

const baseURL = 'http://127.0.0.1:4173';

export default defineConfig({
  testDir: './tests',
  outputDir: '../../target/playground/browser',
  use: {
    baseURL,
    channel: process.env.PLAYWRIGHT_CHANNEL,
    locale: 'zh-CN',
    colorScheme: 'light',
    screenshot: 'only-on-failure',
  },
  webServer: {
    command: 'pnpm run preview --port 4173 --strictPort',
    url: baseURL,
  },
});
