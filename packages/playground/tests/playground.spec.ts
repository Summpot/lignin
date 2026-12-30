import { test, expect } from '@playwright/test';
import { readFile } from 'node:fs/promises';

const offline = new URL('../../../Lignin-Playground.html', import.meta.url).href;

test.afterEach(async ({ page }) => {
  expect(await page.pageErrors()).toEqual([]);
});

for (const mode of ['static', 'offline']) {
  test(mode + ' • lazy loading, selections, queries and read-only rewrites', async ({ page }) => {
    const network: string[] = [];
    page.on('request', (request) => {
      if (/^https?:/.test(request.url())) network.push(new URL(request.url()).pathname);
    });
    const wasm = () => network.filter((path) => path.endsWith('.wasm'));
    const source = page.locator('.source .cm-content');
    const rule = page.locator('.ligq .cm-content');
    await page.goto(mode === 'offline' ? offline : '/');
    await expect(source.locator('.tok-function').first()).toHaveText('increment');
    await expect(rule.locator('.tok-type')).toHaveText('CallExpr');
    await expect(page.locator('.source .parse-time')).toHaveText(/^解析 <?[\d.]+ ms$/);
    await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
    expect(wasm()).toEqual(mode === 'static' ? ['/wasm/syntax/python/engine_bg.wasm'] : []);

    await rule.press('ControlOrMeta+Enter');
    const hits = page.locator('.hit');
    await expect(hits).toHaveCount(2);
    await hits.last().click();
    await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
    await expect
      .poll(async () => (await source.locator('.cm-tree-span').allTextContents()).join(''))
      .toBe('increment(item)');

    await page.getByRole('button', { name: '改写', exact: true }).click();
    await page.locator('.run').click();
    const diff = page.locator('.diff .cm-content');
    await expect(diff).toHaveAttribute('contenteditable', 'false');
    await expect(diff.locator('.cm-changedLine').first()).toContainText('return (points + 1) * 2');
    await expect(source).toContainText('return increment(points) * 2');
    await expect(diff.locator('.cm-chunkButtons')).toHaveCount(0);
    if (mode === 'offline') expect(network).toEqual([]);
    else expect(wasm()).toEqual(['/wasm/syntax/python/engine_bg.wasm', '/wasm/workspace/all/engine_bg.wasm']);
  });

  test(mode + ' • grammar search and download keep the active document intact', async ({ page }) => {
    const network: string[] = [];
    page.on('request', (r) => {
      if (/^https?:/.test(r.url())) network.push(new URL(r.url()).pathname);
    });
    await page.goto(mode === 'offline' ? offline : '/');
    await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
    expect(network.filter((url) => url.endsWith('.lig'))).toEqual([]);
    const timer = await page.locator('.source .parse-time').innerText();
    const open = page.getByRole('button', { name: '查看 Python 语法' });
    await open.click();
    const dialog = page.getByRole('dialog', { name: 'Python 语法' });
    await expect(dialog.locator('.cm-content')).toHaveAttribute('contenteditable', 'false');
    await expect(dialog.locator('.tok-comment').first()).toContainText('Lignin grammar for Python');
    await dialog.getByRole('button', { name: '定位 CallExpr' }).click();
    await expect(dialog.locator('.cm-tree-span')).toHaveText('CallExpr');
    await expect(dialog.locator('.cm-tree-span')).toBeInViewport();
    await dialog.getByRole('button', { name: '搜索语法' }).click();
    const search = dialog.getByPlaceholder('查找');
    await search.press('ControlOrMeta+a');
    await search.pressSequentially('FuncDef');
    await search.press('Enter');
    await expect(dialog.locator('.cm-searchMatch-selected')).toContainText('FuncDef');
    await search.press('Escape');
    const download = page.waitForEvent('download');
    await dialog.getByRole('button', { name: '下载 python.lig' }).click();
    const file = await download;
    expect(file.suggestedFilename()).toBe('python.lig');
    const original = new URL('../../../grammars/python/python.lig', import.meta.url);
    expect(await readFile(await file.path(), 'utf8')).toBe(await readFile(original, 'utf8'));
    await page.keyboard.press('Escape');
    await expect(dialog).toHaveCount(0);
    await expect(open).toBeFocused();
    await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
    await expect(page.locator('.source .parse-time')).toHaveText(timer);
    if (mode === 'offline') expect(network).toEqual([]);
    else {
      expect(network).toContain('/grammars/python.lig');
      expect(network.filter((path) => path.endsWith('.wasm'))).toEqual([
        '/wasm/syntax/python/engine_bg.wasm',
        '/wasm/syntax/lig/engine_bg.wasm',
      ]);
    }
  });
}

test('switching locale translates the editor and results without losing drafts or undo', async ({ page }) => {
  await page.goto('/');
  const source = page.locator('.source .cm-content');
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-Hans');
  await source.press('ControlOrMeta+a');
  await page.keyboard.insertText('increment("你好")');
  await page.locator('.run').click();
  await expect(page.locator('.hit')).toHaveCount(1);
  await source.press('ControlOrMeta+f');
  await expect(page.getByPlaceholder('查找', { exact: true })).toBeVisible();
  await page.getByRole('combobox', { name: '界面语言' }).selectOption('en');
  await expect(page.getByPlaceholder('Find', { exact: true })).toBeVisible();
  await expect(source).toHaveAttribute('aria-label', 'Source code');
  await expect(source).toHaveText('increment("你好")');
  await expect(page.locator('.output strong')).toHaveText('Matches');
  await expect(page.locator('.hit')).toHaveCount(1);
  await expect(page.locator('.source .parse-time')).toHaveText(/^Parse <?[\d.]+ ms$/);
  await page.locator('.cm-search button[name=close]').click();
  await source.press('ControlOrMeta+z');
  await expect(source).toContainText('def increment(value)');
  await page.reload();
  await expect(page.locator('html')).toHaveAttribute('lang', 'en');
  await expect(page.getByRole('combobox', { name: 'Interface language' })).toHaveValue('en');
});

test.describe('English browser', () => {
  test.use({ locale: 'en-US', viewport: { width: 360, height: 760 } });

  test('on a phone a TSX node can be located in its inherited JavaScript grammar', async ({ page }) => {
    await page.goto('/');
    await page.getByRole('combobox', { name: 'Programming language' }).selectOption('tsx');
    await expect(page.locator('.phone .parse-time')).toBeVisible();
    await page.getByRole('button', { name: 'Tree & results' }).click();
    await page
      .locator('.tree-row .kind')
      .filter({ hasText: /^Program$/ })
      .click();
    await page.getByRole('button', { name: 'View TSX grammar' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.locator('.tabs button')).toHaveText(['tsx.lig', 'typescript.lig', 'javascript.lig']);
    await expect(dialog.locator('.tabs button').last()).toBeInViewport({ ratio: 1 });
    await dialog.getByRole('button', { name: 'Find Program' }).click();
    await expect(dialog.locator('.tabs .on')).toHaveText('javascript.lig');
    await expect(dialog.locator('.cm-tree-span')).toHaveText('Program');
    await expect(dialog.locator('.cm-tree-span')).toBeInViewport();
    await dialog.getByRole('button', { name: 'typescript.lig' }).click();
    await expect(dialog.locator('.cm-content')).toContainText('(grammar typescript');
    await page.keyboard.press('ControlOrMeta+f');
    await expect(dialog.getByPlaceholder('Find')).toBeFocused();
    await page.keyboard.press('Escape');
    await dialog.getByRole('button', { name: 'Close' }).click();
    await expect(page.locator('.language select')).toHaveValue('tsx');
  });
});

test('a failed grammar fetch can be retried without losing editor state', async ({ page, context }) => {
  await context.route('**/grammars/python.lig', (route) => route.abort(), { times: 1 });
  await page.goto('/');
  await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
  await page.locator('.grammar-open').click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('alert')).toContainText('无法加载 python.lig');
  await dialog.getByRole('button', { name: '重试' }).click();
  await expect(dialog.locator('.cm-content')).toContainText('(grammar python');
});

test('locale switching works with storage disabled in the standalone file', async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(window, 'localStorage', {
      get() {
        throw new DOMException('Storage blocked', 'SecurityError');
      },
    });
  });
  await page.goto(offline);
  await page.getByRole('combobox', { name: '界面语言' }).selectOption('en');
  await expect(page.getByRole('button', { name: 'View Python grammar' })).toBeVisible();
  await expect(page.locator('.source .parse-time')).toHaveText(/^Parse <?[\d.]+ ms$/);
});

test('a slow parser download does not block a newer language', async ({ page, context }) => {
  let resume!: () => void;
  const waiting = new Promise<void>((resolve) => {
    resume = resolve;
  });
  let started = false;
  await context.route('**/syntax/go/engine.js', async (route) => {
    started = true;
    await waiting;
    await route.continue();
  });
  await page.goto('/');
  const select = page.getByRole('combobox', { name: '编程语言' });
  await select.selectOption('go');
  try {
    await expect.poll(() => started).toBe(true);
    await select.selectOption('json');
    await expect(page.locator('.tree-row.current .kind')).toHaveText('Pair');
    await expect(page.locator('.ligq .tok-namespace')).toHaveText('json');
  } finally {
    resume();
  }
  await select.selectOption('go');
  await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
});

test('Unicode edits and query navigation on a phone', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/');
  const source = page.locator('.source .cm-content');
  await source.press('ControlOrMeta+a');
  await page.keyboard.insertText('message = "你好 🌿"\nprint(increment(42))');
  await expect(source.locator('.tok-string')).toHaveText('"你好 🌿"');
  await page.locator('.run').click();
  await expect(page.locator('.hit code')).toHaveText('2:7');
  await page.locator('.hit').click();
  await expect(source).toBeVisible();
  expect((await source.locator('.cm-tree-span').allTextContents()).join('')).toBe('increment(42)');
});

test('cancel a pending query and retry after a transient load error', async ({ page, context }) => {
  await context.route(
    '**/workspace/all/engine.js',
    async (route) => {
      const response = await route.fetch();
      await route.fulfill({ response, body: 'await new Promise(() => {});\n' + (await response.text()) });
    },
    { times: 1 },
  );
  await page.goto('/');
  await expect(page.locator('.tok-function').first()).toBeVisible();
  const run = page.locator('.run');
  const loading = page.waitForRequest('**/workspace/all/engine.js');
  await run.click();
  await loading;
  await expect(run).toHaveText('停止');
  await run.click();
  await expect(page.locator('.led')).toBeVisible();
  await expect(page.locator('.output')).toHaveCount(0);

  await context.route('**/workspace/all/engine.js', (route) => route.abort(), { times: 1 });
  await run.click();
  await expect(page.getByRole('alert')).toContainText('无法初始化分析引擎');
  await page.getByRole('combobox', { name: '界面语言' }).selectOption('en');
  await expect(page.getByRole('alert')).toContainText('Could not start the analysis engine');
  await page.getByRole('button', { name: 'Retry' }).click();
  await expect(page.locator('.hit')).toHaveCount(2);
});
