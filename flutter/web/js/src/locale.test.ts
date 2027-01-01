import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createTranslator } from './common';
import { localeFiles } from './generated/translations';

const baseURI = 'https://controller.example/custom/';
const key = 'Connection Error';

function browser(fetch: typeof window.fetch, language = 'en-US', location = baseURI) {
  return { fetch, navigator: { language }, document: { baseURI }, location: new URL(location) } as unknown as Window;
}

test('default and saved aliases fetch only the selected content-hashed dictionary under the app base', async () => {
  const fetch = jest.fn();
  const { prepare, translate, startupFont } = createTranslator(browser(fetch, 'zh-Hant'));
  for (const [saved, code] of [['default', 'zh-tw'], ['zh-Hans', 'zh-cn'], ['pt-AO', 'pt-pt'], ['br', 'pt-br'], ['de', 'de']]) {
    const data = readFileSync(join(__dirname, 'generated/locales', localeFiles[code]));
    const hash = createHash('sha256').update(data).digest('hex').slice(0, 16);
    fetch.mockResolvedValueOnce(new Response(data.toString()));
    await prepare(saved);
    const [url, options] = fetch.mock.calls.at(-1)!;
    expect(url.href).toBe(`${baseURI}js/dist/locales/${code}.${hash}.json`);
    expect(options).toMatchObject({ credentials: 'omit', mode: 'same-origin', redirect: 'error' });
    const table = JSON.parse(data.toString());
    expect(translate('zh-Hant', key, saved)).toBe(table[key]);
    if (code.startsWith('zh-')) {
      expect(startupFont(saved)).toBe(table.__startup_font);
      expect(Buffer.from(startupFont(saved), 'base64').toString('ascii', 0, 4)).toBe('wOF2');
      expect(translate('zh-Hant', '__startup_font', saved)).toBe('__startup_font');
    } else {
      expect(startupFont(saved)).toBe('');
    }
  }
  await prepare('');
  expect(translate('zh_Hant', key, '')).toBe('連線錯誤');
  expect(fetch).toHaveBeenCalledTimes(5);
});

test('unsupported, malformed and unavailable dictionaries fall back to English or the branded key', async () => {
  const fetch = jest.fn().mockResolvedValueOnce(Response.json({ [key]: 8 }))
    .mockResolvedValueOnce(new Response(null, { status: 404 })).mockRejectedValueOnce(new Error('offline'));
  const { prepare, translate, startupFont } = createTranslator(browser(fetch));
  for (const saved of ['en', 'constructor', '../bad', 'fr', 'es', 'de']) {
    await prepare(saved);
    expect(translate('', key, saved)).toBe('Connection error');
    expect(startupFont(saved)).toBe('');
  }
  expect(translate('', 'new-version-of-{App}-tip', 'de')).toBe('There is a new version of App available');
  expect(translate('', 'RustDesk {42}', 'de')).toBe('TcDesk 42');
  await createTranslator(browser(fetch, 'fr', 'https://other.example/')).prepare('');
  expect(fetch).toHaveBeenCalledTimes(3);
});

test('a late download cannot replace a newer language selection', async () => {
  let finish!: (response: Response) => void;
  const fetch = jest.fn().mockReturnValueOnce(new Promise<Response>((resolve) => { finish = resolve; }))
    .mockResolvedValueOnce(Response.json({ [key]: 'Verbindungsfehler' }));
  const { prepare, translate } = createTranslator(browser(fetch));
  const pending = prepare('es');
  await prepare('de');
  finish(Response.json({ [key]: 'Error de conexión' }));
  await pending;
  expect(translate('en', key, 'de')).toBe('Verbindungsfehler');
});
