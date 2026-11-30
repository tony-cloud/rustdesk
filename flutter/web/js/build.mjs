import { build } from 'esbuild';
import { mkdir, readdir, readFile, writeFile } from 'node:fs/promises';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = dirname(fileURLToPath(import.meta.url));
const output = resolve(process.argv[2] || join(root, 'dist'));
await mkdir(output, { recursive: true });
const result = await build({
  absWorkingDir: root,
  entryPoints: ['src/main.ts'],
  outfile: join(output, 'tcdesk.js'),
  bundle: true,
  format: 'esm',
  platform: 'browser',
  target: 'es2022',
  minify: true,
  metafile: true,
  legalComments: 'eof',
});

const packages = new Set();
for (const input of Object.keys(result.metafile.inputs)) {
  const match = /^node_modules\/((?:@[^/]+\/)?[^/]+)\//.exec(input);
  if (match) packages.add(match[1]);
}

const sections = [];
for (const name of [...packages].sort()) {
  const path = join(root, 'node_modules', name);
  const metadata = JSON.parse(await readFile(join(path, 'package.json'), 'utf8'));
  const files = (await readdir(path)).filter((file) => /^(licen[sc]e|notice|copying)(\.|$)/i.test(file)).sort();
  if (files.length === 0) throw new Error(`License file missing for ${name}@${metadata.version}`);
  const notices = await Promise.all(files.map((file) => readFile(join(path, file), 'utf8')));
  sections.push(`${name}@${metadata.version}\n\n${notices.join('\n\n')}`);
}

const license = await readFile(join(root, '../../../LICENCE'), 'utf8');
await writeFile(join(output, 'LICENSES.txt'), [
  'TcDesk web client\n\n' + license,
  ...sections,
].join('\n\n------------------------------------------------------------\n\n'));
console.log(`Built ${relative(process.cwd(), join(output, 'tcdesk.js'))}`);
