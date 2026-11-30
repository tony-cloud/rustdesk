import { webcrypto } from 'node:crypto';
import { installBridge, RuntimeWindow } from './bridge';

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
  browser.setByName?.('query_onlines', '["123"]');
  expect(browser.onRegisteredEvent).toHaveBeenCalledWith(JSON.stringify({
    name: 'callback_query_onlines', onlines: '', offlines: '',
  }));
  expect(browser.dialog).not.toHaveBeenCalled();
  expect(browser.setByName?.('session_add_sync', '{"id":"123"}')).toMatch(/unavailable/);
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
