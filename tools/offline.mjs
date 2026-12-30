import { readFile, writeFile, stat } from 'node:fs/promises';
import { Script } from 'node:vm';
import { gzipSync } from 'node:zlib';
const dist = 'packages/playground/dist/';
const get = (name) => readFile(dist + name, 'utf8');
let html = await get('index.html');
const modules = [];
const languages = JSON.parse(await readFile('packages/playground/src/examples.json', 'utf8'));
const grammars = {};
for (const id of Object.keys(languages)) grammars[id] = await get('grammars/' + id + '.lig');
const list = Object.keys(languages).map((id) => 'syntax/' + id);
for (const name of [...list, 'workspace/all']) {
  const base = 'wasm/' + name + '/engine';
  const code = (await get(base + '.js'))
    .replace(/^export (class|function) /gm, '$1 ')
    .replaceAll('import.meta.url', 'self.location.href')
    .replace('export { initSync, __wbg_init as default };', 'return {Document, default:__wbg_init};');
  const bin = gzipSync(await readFile(dist + base + '_bg.wasm'), { level: 9 }).toString('base64');
  modules.push(
    JSON.stringify(name) + ':{bin:' + JSON.stringify(bin) + ',create:function(){\n' + code + '\n}}',
  );
}
const script = html.match(/<script [^>]*src="\.\/(assets\/[^"]+.js)"><\/script>/);
const css = html.match(/<link [^>]*href="\.\/(assets\/[^"]+.css)">/);
if (!script || !css) throw Error('Expected one Vite entry script and stylesheet in dist/index.html');
const inlineWorker =
  'self.archive={' +
  modules.join(',') +
  '};\nself.grammars=' +
  JSON.stringify(grammars) +
  ';\n' +
  (await get('worker.js'));
new Script(inlineWorker);
const startup =
  'window.__ligninWorker=URL.createObjectURL(new Blob([' +
  JSON.stringify(inlineWorker) +
  '],{type:"text/javascript"}));\n';
const main = (startup + (await get(script[1]))).replace(/<\/script/gi, '<\\/script');
const style = await get(css[1]);
const license = (await get('THIRD_PARTY.txt')).replace(/<\/script/gi, '<\\/script');
html = html.replace(
  '</body>',
  () => '<script type="text/plain" id="third-party-licenses">' + license + '</script></body>',
);
html = html
  .replace(script[0], () => '<script type="module">' + main + '</script>')
  .replace(css[0], () => '<style>' + style + '</style>');
const file = 'Lignin-Playground.html';
await writeFile(file, html);
console.log(file, ((await stat(file)).size / 1048576).toFixed(2) + ' MiB');
