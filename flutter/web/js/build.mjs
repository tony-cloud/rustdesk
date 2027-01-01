import { build } from 'esbuild';
import { execFileSync } from 'node:child_process';
import { copyFile, cp, mkdir, readdir, readFile, writeFile } from 'node:fs/promises';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = dirname(fileURLToPath(import.meta.url));
const output = resolve(process.argv[2] || join(root, 'dist'));
const mediaPackage = '@libav.js/variant-webm-vp9';
const mediaAsset = 'libav-6.11.9.0.2-webm-vp9';
const videoVariant = 'tcdesk-video-r1';
const mediaSources = [
  'Corresponding source archives are in the sources directory of the libav.js release.',
  'https://github.com/Yahweasel/libav.js/releases/download/v6.11.9.0.2/libav.js-6.11.9.0.2.zip',
  'SHA-256: 62fdbaad35e49be43f3cd864120b9f540ddc8c4599abef2f26e6c4b0a5d37d3f',
  'Build scripts and configuration: https://github.com/Yahweasel/libav.js/tree/2baa971a01bdea4545c1c7e4d42855a33d5b8cc2',
].join('\n');
await mkdir(output, { recursive: true });
const result = await build({
  absWorkingDir: root,
  entryPoints: { tcdesk: 'src/main.ts' },
  outdir: output,
  bundle: true,
  format: 'esm',
  splitting: true,
  chunkNames: '[name]-[hash]',
  platform: 'browser',
  target: 'es2022',
  minify: true,
  metafile: true,
  legalComments: 'eof',
});

await cp(join(root, 'src/generated/locales'), join(output, 'locales'), { recursive: true });

const mediaOutput = join(output, 'codecs');
await mkdir(mediaOutput, { recursive: true });
for (const suffix of ['.mjs', '.js', '.wasm.mjs', '.wasm.js', '.wasm.wasm']) {
  const filename = mediaAsset + suffix;
  await copyFile(join(root, 'node_modules', mediaPackage, 'dist', filename), join(mediaOutput, filename));
}
execFileSync('python3', [join(root, 'codecs/build.py'), 'package', mediaOutput], { stdio: 'inherit' });

const packages = new Set([mediaPackage]);
for (const input of Object.keys(result.metafile.inputs)) {
  const match = /^node_modules\/((?:@[^/]+\/)?[^/]+)\//.exec(input);
  if (match) packages.add(match[1]);
}

const sections = [];
for (const name of [...packages].sort()) {
  const path = join(root, 'node_modules', name);
  const metadata = JSON.parse(await readFile(join(path, 'package.json'), 'utf8'));
  const files = (await readdir(path)).filter((file) => /^(licen[sc]e|notice|copying)(\.|$)/i.test(file)).sort();
  const notices = files.length > 0
    ? await Promise.all(files.map((file) => readFile(join(path, file), 'utf8')))
    : [await readFile(join(root, 'licenses', `${name.replaceAll('/', '-')}-${metadata.version}.txt`), 'utf8')];
  if (name === mediaPackage) notices.push(mediaSources);
  sections.push(`${name}@${metadata.version}\n\n${notices.join('\n\n')}`);
}

const license = await readFile(join(root, '../../../LICENCE'), 'utf8');
const startupFontLicense = await readFile(join(root, 'startup-fonts/OFL.txt'), 'utf8');
const videoNotices = await readFile(join(mediaOutput, videoVariant, 'LICENSES.txt'), 'utf8');
await writeFile(join(output, 'LICENSES.txt'), [
  'TcDesk web client\n\n' + license,
  startupFontLicense,
  ...sections,
  `tcdesk-video\n\nCorresponding sources and relink instructions are in codecs/${videoVariant}/sources/.\n\n${videoNotices}`,
].join('\n\n------------------------------------------------------------\n\n'));
console.log(`Built ${relative(process.cwd(), join(output, 'tcdesk.js'))}`);
