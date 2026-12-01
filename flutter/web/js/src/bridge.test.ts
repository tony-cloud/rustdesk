import { webcrypto } from 'node:crypto';
import { installBridge, RuntimeWindow } from './bridge';
import { DisplayInfo, VideoFrame as WireVideoFrame } from './generated/message';
import { BrowserTerminal } from './terminal';
import { BrowserVideo } from './video';

function makeBrowser() {
  const storage = new Map<string, string>();
  return {
    localStorage: {
      getItem: (key: string) => storage.get(key) ?? null,
      setItem: (key: string, value: string) => storage.set(key, value),
    },
    crypto: webcrypto,
    navigator: { userAgent: 'Windows NT' },
    location: new URL('https://controller.example/webui/'),
    document: { addEventListener: jest.fn() },
    addEventListener: jest.fn(),
    onInitFinished: jest.fn(),
    onRegisteredEvent: jest.fn(),
    dialog: jest.fn(),
  } as unknown as RuntimeWindow;
}

test('the Flutter bootstrap can read platform data before init and then settles exactly once', async () => {
  const browser = makeBrowser();
  const ready = installBridge(browser);
  expect(browser.isMobile?.()).toBe(false);
  expect(browser.getByName?.('local_os')).toBe('Windows');
  expect(browser.getByName?.('app-name')).toBe('TcDesk');
  const completions = [browser.init?.(), browser.init?.()];
  expect(browser.onInitFinished).toHaveBeenCalledTimes(0);
  await ready;
  await Promise.all(completions);
  expect(browser.onInitFinished).toHaveBeenCalledTimes(1);
  expect(browser.getByName?.('uuid')).toMatch(/^[a-zA-Z0-9+/]{43}=$/);
});

test('preferences round-trip and Flutter gets the peer event with a nested JSON string', async () => {
  const browser = makeBrowser();
  await installBridge(browser);
  const info = { username: 'User', hostname: 'Test host', platform: 'Linux' };
  browser.localStorage.setItem('peers', JSON.stringify({ '123': { info, tm: 1 } }));
  browser.setByName?.('option:local', JSON.stringify({ name: 'lang', value: 'es' }));
  expect(browser.getByName?.('option:local', 'lang')).toBe('es');
  expect(browser.getByName?.('translate', JSON.stringify({ locale: 'en', text: 'Connection Error' }))).not.toBe('Connection error');
  expect(browser.getByName?.('load_recent_peers')).toBe('');
  expect(browser.onRegisteredEvent).toHaveBeenCalledWith(JSON.stringify({
    name: 'load_recent_peers', peers: JSON.stringify([{ id: '123', ...info, alias: '' }]),
  }));
  expect(browser.dialog).not.toHaveBeenCalled();
  expect(browser.setByName?.('session_add_sync', '{"id":"123","sessionId":"no-decoder"}')).toMatch(/cannot decode/);
});

test('a malformed saved server can be replaced without falling back to the public API', async () => {
  const browser = makeBrowser();
  await installBridge(browser);
  browser.localStorage.setItem('custom-rendezvous-server', 'invalid host');
  expect(browser.getByName?.('api_server')).toBe('');
  expect(browser.getByName?.('test_if_valid_server', 'invalid host')).toBe('Invalid server address');
  browser.setByName?.('option', JSON.stringify({ name: 'custom-rendezvous-server', value: 'example.test' }));
  expect(browser.getByName?.('api_server')).toBe('https://example.test');
});

test('a retired Dart session cannot send commands to its replacement', async () => {
  const decoder = globalThis.VideoDecoder;
  globalThis.VideoDecoder = {
    isConfigSupported: async () => ({ supported: true }),
  } as unknown as typeof VideoDecoder;
  try {
    const browser = makeBrowser();
    await installBridge(browser);
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ id: 'first-host', sessionId: 'old' }))).toBe('');
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ id: 'next-host', sessionId: 'current' }))).toBe('');
    browser.setByName?.('session_close', 'old');
    browser.setByName?.('image_quality', 'low', null, 'old');
    expect(browser.getByName?.('image_quality')).toBe('balanced');
    browser.setByName?.('image_quality', 'best', null, 'current');
    expect(browser.getByName?.('image_quality')).toBe('best');
  } finally {
    globalThis.VideoDecoder = decoder;
  }
});

test('a retired normal terminal cannot send input, resize, or close a same-peer administrator terminal', async () => {
  const browser = makeBrowser();
  await installBridge(browser);
  const dispatch = jest.spyOn(BrowserTerminal.prototype, 'command');
  try {
    const peer = { id: 'test-host', isTerminal: true };
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ ...peer, sessionId: 'normal' }))).toBe('');
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ ...peer, sessionId: 'admin', login_method: 'terminal-admin' }))).toBe('');
    const command = { terminal_id: 0, rows: 24, cols: 80, data: 'ignored' };
    for (const name of ['send_terminal_input', 'resize_terminal', 'close_terminal']) {
      browser.setByName?.(name, JSON.stringify(command), null, 'normal');
    }
    browser.setByName?.('session_close', 'normal');
    expect(dispatch).not.toHaveBeenCalled();
    browser.setByName?.('open_terminal', JSON.stringify(command), null, 'admin');
    expect(dispatch).toHaveBeenCalledWith('open_terminal', command);
  } finally {
    browser.setByName?.('session_close', 'admin');
    dispatch.mockRestore();
  }
});

test('only an authenticated display in the selected capture can deliver video', () => {
  const error = jest.fn();
  const video = new BrowserVideo(makeBrowser(), new Set(), new Set(), jest.fn(), error);
  const frame = WireVideoFrame.fromPartial({
    display: 1, union: { $case: 'vp9s', value: { frames: [{ key: true, data: new Uint8Array([1]) }] } },
  });
  video.push(frame);
  video.setDisplayLayout([DisplayInfo.fromPartial({}), DisplayInfo.fromPartial({})], 0);
  video.push(frame);
  expect(error).not.toHaveBeenCalled();
  expect(video.selectDisplays([1, 100])).toEqual([1]);
  video.push(frame);
  expect(error).toHaveBeenCalledWith('This browser cannot decode VP9');
});
