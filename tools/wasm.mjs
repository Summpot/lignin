import { execFileSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const site = 'packages/playground';
const root = resolve(site, 'public/wasm');
const langs = Object.keys(JSON.parse(readFileSync(site + '/src/examples.json', 'utf8')));
const grammars = resolve(site, 'public/grammars');
mkdirSync(grammars, { recursive: true });
for (const id of langs) copyFileSync(`grammars/${id}/${id}.lig`, resolve(grammars, id + '.lig'));
if (
  process.argv.includes('--if-missing') &&
  ['workspace/all', ...langs.map((id) => 'syntax/' + id)].every((folder) =>
    ['engine.js', 'engine_bg.wasm'].every((name) => existsSync(resolve(root, folder, name))),
  )
)
  process.exit(0);
const targetDir = resolve(process.env.CARGO_TARGET_DIR ?? 'target');
const bindgen = resolve('target/bindgen/bin/wasm-bindgen' + (process.platform === 'win32' ? '.exe' : ''));
const tool = process.env.WASM_BINDGEN ?? (existsSync(bindgen) ? bindgen : 'wasm-bindgen');
const target = 'wasm32-unknown-unknown';
const version = execFileSync(tool, ['--version'], { encoding: 'utf8' }).trim();
if (version !== 'wasm-bindgen 0.2.131') throw Error('Expected wasm-bindgen 0.2.131, got ' + version);
function build(features, folder) {
  const out = resolve(root, folder);
  mkdirSync(out, { recursive: true });
  execFileSync(
    'cargo',
    [
      'build',
      '--locked',
      '--release',
      '-p',
      'lignin-playground',
      '--target',
      target,
      '--target-dir',
      targetDir,
      '--no-default-features',
      '--features',
      features.join(','),
    ],
    { stdio: 'inherit' },
  );
  execFileSync(
    tool,
    [
      '--target',
      'web',
      '--no-typescript',
      '--out-name',
      'engine',
      '--out-dir',
      out,
      resolve(targetDir, target, 'release/lignin_playground.wasm'),
    ],
    { stdio: 'inherit' },
  );
}
build(['workspace', ...langs], 'workspace/all');
for (const id of langs) build([id], 'syntax/' + id);
console.log(langs.length + ' syntax modules and 1 analysis module ready.');
