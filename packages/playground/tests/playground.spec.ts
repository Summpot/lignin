import { test, expect } from '@playwright/test';
import { readFile } from 'node:fs/promises';
import { expectations } from './expectations';

const offline = new URL('../../../Lignin-Playground.html', import.meta.url).href;

test.afterEach(async ({ page }) => {
  expect(await page.pageErrors()).toEqual([]);
});

for (const mode of ['static', 'offline']) {
  test(mode + ' • copy the full tree or a focused subtree, including hidden descendants', async ({
    page,
    context,
  }) => {
    await context.grantPermissions(['clipboard-read', 'clipboard-write']);
    await page.goto(mode === 'offline' ? offline : '/');
    await page.locator('.language select').selectOption('json');
    const tree = page.getByRole('tree');
    const copy = page.getByRole('button', { name: '复制语法树' });
    const clipboard = () => page.evaluate(async () => (await navigator.clipboard.readText()).replace(/\r\n/g, '\n'));
    await expect(tree.locator('.current .kind')).toHaveText('Pair');
    await expect(copy).toHaveAttribute('title', /复制选中的子树/);
    await page.getByPlaceholder('查找节点').fill('Pair');
    await expect(tree.getByText('NullValue')).toHaveCount(0);
    await copy.click();
    await expect(copy).toHaveAttribute('title', '已复制');
    const full = await clipboard();
    expect(full).toMatch(/^Document \[1:1 – 6:2\]\n  value: Object /);
    expect(full).toContain('\n        value: NullValue [5:15 – 5:19] "null"');
    expect(full).not.toContain('key: STRING');
    expect(full.split('\n')).toHaveLength(Number(await page.locator('.tree-title .count').textContent()));

    await page.getByRole('checkbox', { name: '词法单元' }).check();
    await tree.locator('.current .kind').click();
    await expect(tree).toBeFocused();
    await tree.press('ControlOrMeta+c');
    await expect.poll(clipboard).toBe(
      [
        'first: Pair [2:3 – 2:21] "\\"message\\": \\"你好 🌿\\""',
        '  key: STRING [2:3 – 2:12] "\\"message\\""',
        '  COLON [2:12 – 2:13] ":"',
        '  value: StringValue [2:14 – 2:21] "\\"你好 🌿\\""',
        '    value: STRING [2:14 – 2:21] "\\"你好 🌿\\""',
      ].join('\n'),
    );
    await expect(tree).toBeFocused();
    await page.locator('.source .cm-content').press('ControlOrMeta+a');
    await page.keyboard.press('ControlOrMeta+c');
    await expect.poll(clipboard).toMatch(/^\{\n  "message": "你好 🌿"/);

    await page.locator('.locale select').selectOption('en');
    const english = page.getByRole('button', { name: 'Copy tree' });
    await expect(english).toHaveAttribute('title', /selected subtree/);
    if (mode === 'offline') {
      await page.evaluate(() => Object.defineProperty(navigator.clipboard, 'writeText', { value: undefined }));
    }
    await english.click();
    await expect(english).toHaveAttribute('title', 'Copied');
    await expect.poll(clipboard).toContain('\n        key: STRING [2:3 – 2:12] "\\"message\\""');
    await expect(english).toBeFocused();
  });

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
    expect(await page.evaluate(() => crossOriginIsolated)).toBe(mode === 'static');
    const bar = page.locator('.source .toolbar .timing-bar');
    const stages = bar.getByRole('button');
    await expect(stages).toHaveCount(3);
    await expect(bar).toHaveText('');
    await expect(page.locator('footer, .parse-time')).toHaveCount(0);
    await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
    expect(wasm()).toEqual(mode === 'static' ? ['/wasm/syntax/python/engine_bg.wasm'] : []);

    await rule.press('ControlOrMeta+Enter');
    const hits = page.locator('.hit');
    await expect(hits).toHaveCount(2);
    await expect(stages).toHaveCount(4);
    const parse = bar.locator('button[data-stage="parse"]');
    await parse.hover();
    const tip = bar.getByRole('tooltip');
    await expect(tip.locator('.tip-heading b')).toHaveText(/^(?:<?[\d.]+ (?:μs|ms|s)|低于精度)$/);
    const lastParse = await tip.locator('.tip-heading b').innerText();
    await stages.nth(2).hover();
    await expect(tip.locator('.tip-heading')).toContainText('查询');
    await hits.last().click();
    await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
    await expect
      .poll(async () => (await source.locator('.cm-tree-span').allTextContents()).join(''))
      .toBe('increment(item)');

    await page.getByRole('button', { name: '改写', exact: true }).click();
    await expect(stages).toHaveCount(3);
    await page.locator('.run').click();
    const diff = page.locator('.diff .cm-content');
    await expect(diff).toHaveAttribute('contenteditable', 'false');
    await expect(diff.locator('.cm-changedLine').first()).toContainText('return (points + 1) * 2');
    await expect(stages).toHaveCount(4);
    await expect(stages.nth(2)).toHaveAccessibleName(/^改写 /);
    await expect(parse).toHaveAccessibleName('解析 已复用');
    await expect(parse).toHaveCSS('flex-grow', '0');
    await parse.hover();
    await expect(tip.locator('.tip-hint')).toContainText(lastParse);
    await expect(source).toContainText('return increment(points) * 2');
    await expect(diff.locator('.cm-chunkButtons')).toHaveCount(0);
    if (mode === 'offline') expect(network).toEqual([]);
    else expect(wasm()).toEqual(['/wasm/syntax/python/engine_bg.wasm', '/wasm/workspace/all/engine_bg.wasm']);
  });

  test(mode + ' • every sample previews a rewrite without changing the source', async ({ page }) => {
    test.slow();
    await page.goto(mode === 'offline' ? offline : '/');
    await page.getByRole('button', { name: '改写', exact: true }).click();
    for (const [language, [, , , preview]] of Object.entries(expectations)) {
      await test.step(language, async () => {
        await page.locator('.language select').selectOption(language);
        await page.locator('.run').click();
        await expect(page.locator('.diff .cm-content')).toContainText(preview);
        await expect(page.locator('.source .cm-content')).not.toContainText(preview);
        await expect(page.getByRole('alert')).toHaveCount(0);
      });
    }
  });

  test(mode + ' • every sample highlights and queries its selected node kind', async ({ page }) => {
    test.slow();
    await page.goto(mode === 'offline' ? offline : '/');
    const select = page.locator('.language select');
    const source = page.locator('.source .cm-content');
    const run = page.locator('.run');
    await expect(select.locator('option')).toHaveCount(Object.keys(expectations).length);
    for (const [language, [kind, token, role]] of Object.entries(expectations)) {
      await test.step(language, async () => {
        await select.selectOption(language);
        await expect(page.locator('.tree-row.current .kind')).toHaveText(kind);
        await expect.poll(() => source.locator('.tok-' + role).allTextContents()).toContain(token);
        const pattern = language === 'go' || language === 'python' ? kind : language + '::' + kind;
        await expect(page.locator('.ligq .cm-content')).toContainText(pattern);
        await run.click();
        await expect(page.locator('.hit').first()).toBeVisible();
        await expect(page.getByRole('alert')).toHaveCount(0);
      });
    }
  });

  test(mode + ' • grammar search and download keep the active document intact', async ({ page }) => {
    const network: string[] = [];
    page.on('request', (r) => {
      if (/^https?:/.test(r.url())) network.push(new URL(r.url()).pathname);
    });
    await page.goto(mode === 'offline' ? offline : '/');
    await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
    expect(network.filter((url) => url.endsWith('.lig'))).toEqual([]);
    const parse = page.locator('.timing-bar button').first();
    const timer = await parse.getAttribute('aria-label');
    const open = page.getByRole('button', { name: '查看 Python 语法' });
    await open.click();
    const dialog = page.getByRole('dialog', { name: 'Python 语法' });
    const grammar = dialog.locator('.grammar-source');
    await expect(grammar).toBeVisible();
    expect(await grammar.evaluate((el: HTMLElement) => el.isContentEditable)).toBe(false);
    await expect(dialog.locator('.tok-comment').first()).toContainText('Lignin grammar for Python');
    await dialog.getByRole('button', { name: '定位 CallExpr' }).click();
    await expect(dialog.locator('.grammar-current')).toHaveText('CallExpr');
    await expect(dialog.locator('.grammar-current')).toBeInViewport();
    await dialog.getByRole('button', { name: '搜索语法' }).click();
    const search = dialog.getByPlaceholder('查找');
    await search.fill('FuncDef');
    await search.press('Enter');
    await expect(dialog.locator('.grammar-current')).toContainText('FuncDef');
    await expect(dialog.locator('.grammar-current')).toBeInViewport();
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
    await expect(parse).toHaveAccessibleName(timer!);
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

for (const colorScheme of ['light', 'dark'] as const) {
  test(colorScheme + ' • selection is uniform on the head line and over tree marks', async ({ page }) => {
    await page.emulateMedia({ colorScheme });
    await page.goto('/');
    await page.locator('.language select').selectOption('rust');
    const tree = page.getByRole('tree');
    const editor = page.locator('.source .cm-editor');
    const source = editor.locator('.cm-content');
    const active = source.locator('.cm-activeLine');
    const mark = source.locator('.cm-tree-span').first();
    const transparent = 'rgba(0, 0, 0, 0)';
    const selection = colorScheme === 'light' ? 'rgb(182, 234, 213)' : 'rgb(39, 95, 79)';
    await tree.getByText('StructItem', { exact: true }).click();
    await expect(tree).toBeFocused();
    await expect(mark).not.toHaveCSS('background-color', transparent);
    await expect(mark).not.toHaveCSS('box-shadow', 'none');

    async function checkSelection(head: string) {
      await expect(source).toBeFocused();
      await expect(active).toHaveText(head);
      await expect(active).toHaveCSS('background-color', transparent);
      await expect(mark).toHaveCSS('box-shadow', 'none');
      await expect(mark).toHaveCSS('background-color', transparent);
      await expect.poll(() => editor.evaluate((el, color) => {
        const line = el.querySelector('.cm-activeLine')!.getBoundingClientRect();
        const y = line.top + line.height / 2;
        const rects = [...el.querySelectorAll('.cm-selectionBackground')];
        return rects.every((rect) => getComputedStyle(rect).backgroundColor === color) && rects.some((rect) => {
          const box = rect.getBoundingClientRect();
          return box.width > 0 && box.top <= y && y < box.bottom;
        });
      }, selection)).toBe(true);
    }

    const first = 'pub struct Point {';
    await source.press('ControlOrMeta+Home');
    await expect(active).not.toHaveCSS('background-color', transparent);
    await source.press('Shift+End');
    await checkSelection(first);
    await source.press('End');
    await source.press('Shift+Home');
    await checkSelection(first);
    await source.press('ControlOrMeta+a');
    await checkSelection('}');
    await source.press('ControlOrMeta+End');
    await source.press('ControlOrMeta+Shift+Home');
    await checkSelection(first);
    const top = (await source.locator('.cm-line').first().boundingBox())!;
    const bottom = (await source.locator('.cm-line').last().boundingBox())!;
    await page.mouse.move(bottom.x + 25, bottom.y + bottom.height / 2);
    await page.mouse.down();
    await page.mouse.move(top.x + 13, top.y + top.height / 2, { steps: 6 });
    await page.mouse.up();
    await checkSelection(first);
    await source.press('ArrowLeft');
    await expect(active).not.toHaveCSS('background-color', transparent);
    await expect(mark).not.toHaveCSS('box-shadow', 'none');
    await tree.locator('.current .kind').click();
    await tree.press('ArrowDown');
    await expect(tree).toBeFocused();
    await expect(mark).not.toHaveCSS('background-color', transparent);

    const rule = page.locator('.ligq');
    await rule.locator('.cm-content').press('ControlOrMeta+a');
    await expect(rule.locator('.cm-activeLine')).toHaveCSS('background-color', transparent);
    await expect(rule.locator('.cm-selectionBackground').first()).toHaveCSS('background-color', selection);
  });
}

test('a denied tree copy reports the failure and leaves the source alone', async ({ page }) => {
  await page.goto('/');
  await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
  await page.evaluate(() => {
    Object.defineProperty(navigator, 'clipboard', { value: undefined });
    document.execCommand = () => false;
  });
  const copy = page.getByRole('button', { name: '复制语法树' });
  await copy.click();
  await expect(page.getByRole('alert')).toContainText('无法复制语法树');
  await expect(copy).toBeFocused();
  await expect(page.locator('.source .cm-selectionBackground')).toHaveCount(0);
});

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
  await expect(page.locator('.stage').first()).toHaveAccessibleName(/^Parse <?[\d.]+ (?:μs|ms|s|tick)$/);
  await page
    .getByRole('group', { name: 'Stage timings' })
    .getByRole('button', { name: /^Query / })
    .hover();
  await expect(page.getByRole('tooltip')).toContainText('Run the query');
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
    await expect(page.locator('.source .timing-bar')).toBeVisible();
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
    await expect(dialog.locator('.grammar-current')).toHaveText('Program');
    await expect(dialog.locator('.grammar-current')).toBeInViewport();
    await dialog.getByRole('button', { name: 'typescript.lig' }).click();
    await expect(dialog.locator('.grammar-source')).toContainText('(grammar typescript');
    await page.keyboard.press('ControlOrMeta+f');
    await expect(dialog.getByPlaceholder('Find')).toBeFocused();
    await page.keyboard.press('Escape');
    await dialog.getByRole('button', { name: 'Close' }).click();
    await expect(page.locator('.language select')).toHaveValue('tsx');
  });
});

test('stage popovers show the focused or hovered measurement without moving the bar', async ({
  page,
  context,
}) => {
  await context.route('**/worker.js', async (route) => {
    const response = await route.fetch();
    await route.fulfill({
      response,
      body: `
        self.onmessage = ({ data: { id, program } }) => {
          if (!id) return;
          postMessage({
            id, tree: { rows: [], kinds: {}, highlights: [], diagnostics: [] },
            parseMs: 0.125, reused: false, inspectMs: 1.375, queryMs: program ? 0 : null,
            result: null, problem: ''
          });
        };
      `,
    });
  });
  await page.goto('/');
  const bar = page.getByRole('group', { name: '各阶段耗时' });
  const stages = bar.getByRole('button');
  const tip = bar.getByRole('tooltip');
  await expect(tip).toHaveCount(0);
  await expect(stages).toHaveCount(3);
  await expect(page.getByRole('button', { name: '复制语法树' })).toBeDisabled();
  const before = (await bar.boundingBox())!;
  const diagnostics = (await page.locator('.source .diagnostics').boundingBox())!;
  const gap = diagnostics.x - before.x - before.width;
  expect(gap).toBeGreaterThanOrEqual(0);
  expect(gap).toBeLessThan(20);
  expect(before.width).toBeLessThanOrEqual(110);
  const [parse, inspect, map] = await stages.evaluateAll((buttons) =>
    buttons.map((button) => parseFloat(button.style.flexGrow)),
  );
  expect(parse + inspect + map).toBeCloseTo(100, 2);
  expect(inspect / parse).toBeCloseTo(11, 2);
  await stages.first().hover();
  await expect(tip.locator('.tip-heading b')).toHaveText('125 μs');
  await expect(tip.locator('.tip-summary')).toContainText('%');
  expect(await stages.first().evaluate((el) => getComputedStyle(el, '::before').outlineStyle)).toBe('solid');
  await stages.nth(1).hover();
  await expect(tip).toHaveCount(1);
  await expect(tip.locator('.tip-heading b')).toHaveText('1.375 ms');
  await expect(tip).not.toContainText('125 μs');
  expect(await bar.boundingBox()).toEqual(before);
  await page.locator('.source .doc-label > strong').hover();
  await expect(tip).toHaveCount(0);
  await stages.first().focus();
  await expect(tip).toContainText('125 μs');
  await page.keyboard.press('Tab');
  await expect(tip).toContainText('1.375 ms');
  await page.keyboard.press('Escape');
  await expect(tip).toHaveCount(0);
  await page.locator('.run').click();
  const query = bar.locator('button[data-stage="query"]');
  await expect(query).toHaveCSS('flex-grow', '0');
  await query.hover();
  await expect(tip.locator('.tip-heading b')).toHaveText('低于精度');
});

test.describe('touch input', () => {
  test.use({ hasTouch: true, viewport: { width: 320, height: 700 } });

  test('each stage opens on tap and the tooltip stays inside the source panel', async ({ page }) => {
    await page.goto('/');
    await page.locator('.language select').selectOption('go');
    const tip = page.getByRole('tooltip');
    for (const id of ['parse', 'inspect', 'map']) {
      await page.locator('button[data-stage="' + id + '"]').tap();
      await expect(tip).toHaveAttribute('data-stage', id);
      await expect(tip).toBeInViewport({ ratio: 1 });
    }
    await page.locator('.source .doc-label > strong').tap();
    await expect(tip).toHaveCount(0);
  });
});

test('pasting, querying and editing a large source preserves positions through the last line', async ({
  page,
}) => {
  await page.goto('/');
  await page.locator('.language select').selectOption('json');
  await expect(page.locator('.source .timing-bar')).toBeVisible();
  const source = page.locator('.source .cm-content');
  await source.press('ControlOrMeta+a');
  await source.evaluate((el) => {
    const clipboardData = new DataTransfer();
    const row = '  "中文 🌿 ' + 'abcdefgh'.repeat(16) + '",\n';
    clipboardData.setData('text/plain', '[\n' + row.repeat(3000) + '  {"flag": true}\n]');
    el.dispatchEvent(new ClipboardEvent('paste', { clipboardData, bubbles: true, cancelable: true }));
  });
  await expect(page.locator('.tree-title .count')).toHaveText(/^3\d{3}$/);
  await expect(page.getByRole('alert')).toHaveCount(0);
  await page.locator('.run').click();
  const hit = page.locator('.hit');
  await expect(hit.locator('code')).toHaveText('3002:4');
  await hit.click();
  await expect(source).toBeFocused();
  expect(await page.evaluate(() => getSelection()?.toString())).toBe('"flag": true');
  await page.keyboard.insertText('"flag": false');
  await page.locator('.run').click();
  await expect(hit.locator('code')).toHaveText('3002:4');
  await hit.click();
  await expect(page.locator('.diagnostics')).toHaveText('0');
  await expect
    .poll(async () => (await source.locator('.cm-tree-span').allTextContents()).join(''))
    .toBe('"flag": false');
});

test('diagnostics remain reachable beside the source controls', async ({ page }) => {
  await page.goto('/');
  await page.locator('.language select').selectOption('json');
  const source = page.locator('.source .cm-content');
  await source.press('ControlOrMeta+a');
  await page.keyboard.insertText('{"key": }');
  const diagnostics = page.locator('.source .diagnostics.bad');
  await expect(diagnostics).toHaveAccessibleName(/^[1-9]\d* 条诊断$/);
  await diagnostics.click();
  await expect(page.locator('.output strong')).toHaveText('诊断');
  await expect(page.locator('.hit.bad').first()).toBeVisible();
});

test('a long grammar scrolls without replacing lines or changing the scroll range', async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 760 });
  await page.goto('/');
  await page.locator('.language select').selectOption('csharp');
  await page.locator('.grammar-open').click();
  const grammar = page.locator('.grammar-source');
  await expect(grammar).toBeVisible();
  const text = await readFile(new URL('../../../grammars/csharp/csharp.lig', import.meta.url), 'utf8');
  expect(await grammar.textContent()).toBe(text.replace(/\r\n?/g, '\n'));
  const changes = await grammar.evaluate(async (el) => {
    await document.fonts.ready;
    let mutations = 0;
    const observer = new MutationObserver((items) => (mutations += items.length));
    observer.observe(el, { subtree: true, childList: true });
    const heights = new Set([el.scrollHeight]);
    for (const fraction of [0.25, 0.5, 1, 0.1]) {
      el.scrollTop = fraction * el.scrollHeight;
      await new Promise(requestAnimationFrame);
      heights.add(el.scrollHeight);
    }
    observer.disconnect();
    return { mutations, heights: heights.size, overflow: el.scrollWidth - el.clientWidth };
  });
  expect(changes).toEqual({ mutations: 0, heights: 1, overflow: 0 });
  await grammar.press('ControlOrMeta+f');
  const input = page.getByPlaceholder('查找', { exact: true });
  await input.fill('kw_if');
  const current = page.locator('.grammar-current');
  await expect(current).toHaveText('KW_IF');
  await expect(current).toBeInViewport();
  await page.getByRole('button', { name: '区分大小写' }).click();
  await expect(current).toHaveCount(0);
  await page.getByRole('button', { name: '正则表达式' }).click();
  await input.fill('KW_(IF|ELSE)');
  await expect(current).toBeInViewport();
  const first = await current.innerText();
  await input.press('Enter');
  await expect(current).not.toHaveText(first);
  await input.press('Shift+Enter');
  await expect(current).toHaveText(first);
  await input.press('Escape');
  await expect(grammar).toBeFocused();
});

test('the tree keeps the right rows visible across scroll jumps, selection and filtering', async ({
  page,
}) => {
  await page.goto('/');
  await page.locator('.language select').selectOption('json');
  const source = page.locator('.source .cm-content');
  await source.press('ControlOrMeta+a');
  await page.keyboard.insertText(
    JSON.stringify(
      Array.from({ length: 300 }, (_, i) => 'row-' + i),
      null,
      2,
    ),
  );
  await expect(page.locator('.tree-title .count')).toHaveText('303');
  await page.getByRole('button', { name: '展开全部' }).click();
  const tree = page.getByRole('tree');
  await tree.evaluate((el) => (el.scrollTop = el.scrollHeight));
  const last = tree.getByText('"row-299"', { exact: true });
  await expect(last).toBeInViewport();
  await last.click();
  await expect(source.locator('.cm-tree-span')).toHaveText('"row-299"');
  await page.getByPlaceholder('查找节点').fill('Array');
  await expect(tree.locator('.kind')).toHaveText(['Document', 'Array']);
  await page.getByRole('button', { name: '清空筛选' }).click();
  await expect(last).toBeInViewport();
  await tree.press('Home');
  await expect(tree.locator('.current .kind')).toHaveText('Document');
  await expect(tree.locator('.current')).toBeInViewport();
});

test('a failed grammar fetch can be retried without losing editor state', async ({ page, context }) => {
  await context.route('**/grammars/python.lig', (route) => route.abort(), { times: 1 });
  await page.goto('/');
  await expect(page.locator('.tree-row.current .kind')).toHaveText('CallExpr');
  await page.locator('.grammar-open').click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('alert')).toContainText('无法加载 python.lig');
  await dialog.getByRole('button', { name: '重试' }).click();
  await expect(dialog.locator('.grammar-source')).toContainText('(grammar python');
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
  await expect(page.locator('.stage').first()).toHaveAccessibleName(/^Parse <?[\d.]+ (?:μs|ms|s|tick)$/);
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
  await expect(page.locator('.timing-bar')).toBeVisible();
  await expect(page.locator('.output')).toHaveCount(0);

  await context.route('**/workspace/all/engine.js', (route) => route.abort(), { times: 1 });
  await run.click();
  await expect(page.getByRole('alert')).toContainText('无法初始化分析引擎');
  await expect(page.getByRole('button', { name: '复制语法树' })).toBeDisabled();
  await page.getByRole('combobox', { name: '界面语言' }).selectOption('en');
  await expect(page.getByRole('alert')).toContainText('Could not start the analysis engine');
  await page.getByRole('button', { name: 'Retry' }).click();
  await expect(page.locator('.hit')).toHaveCount(2);
});
