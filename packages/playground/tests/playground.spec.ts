import { test, expect } from '@playwright/test';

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
}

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
  const select = page.getByRole('combobox');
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
  await page.getByRole('button', { name: '重试' }).click();
  await expect(page.locator('.hit')).toHaveCount(2);
});
