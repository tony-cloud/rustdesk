import { webcrypto } from 'node:crypto';
import { AccountScope } from './account_scope';
import { installBridge, RuntimeWindow } from './bridge';
import { BrowserSession } from './connection';
import { cryptoReady } from './crypto';
import { DisplayInfo, OptionMessage_BoolOption, VideoFrame as WireVideoFrame } from './generated/message';
import { BrowserSettings } from './settings';
import { BrowserTerminal } from './terminal';
import { BrowserVideo } from './video';
import { emptyDecoders } from './video_formats';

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
    document: { addEventListener: jest.fn(), baseURI: 'https://controller.example/webui/' },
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

test('Flutter starts without encryption and a failed load stops the session before connecting', async () => {
  const browser = makeBrowser();
  const events: Record<string, string>[] = [];
  browser.onGlobalEvent = (value) => events.push(JSON.parse(value));
  const socket = globalThis.WebSocket;
  const connect = jest.fn();
  const load = jest.fn(() => { throw new Error('Unavailable'); });
  try {
    globalThis.WebSocket = connect as unknown as typeof WebSocket;
    jest.doMock('libsodium-wrappers', load);
    await jest.isolateModulesAsync(async () => {
      const { installBridge } = jest.requireActual<typeof import('./bridge')>('./bridge');
      await installBridge(browser);
      await browser.init?.();
      expect(browser.onInitFinished).toHaveBeenCalledTimes(1);
      expect(load).not.toHaveBeenCalled();
      expect(browser.setByName?.('session_add_sync', '{"id":"123","sessionId":"files","isFileTransfer":true}')).toBe('');
      browser.setByName?.('session_start', '{"sessionId":"files"}');
      await new Promise<void>((resolve) => setImmediate(resolve));
      expect(events).toContainEqual(expect.objectContaining({
        name: 'msgbox', title: 'Connection Error', text: expect.stringContaining('session encryption'),
      }));
      expect(connect).not.toHaveBeenCalled();
    });
  } finally {
    browser.setByName?.('session_close', 'files');
    jest.dontMock('libsodium-wrappers');
    globalThis.WebSocket = socket;
  }
});

test('preferences round-trip and Flutter gets the peer event with a nested JSON string', async () => {
  const browser = makeBrowser();
  await installBridge(browser);
  const info = { username: 'User', hostname: 'Test host', platform: 'Linux' };
  browser.localStorage.setItem('peers', JSON.stringify({ '123': { info, tm: 1 } }));
  browser.setByName?.('option:local', JSON.stringify({ name: 'lang', value: 'en' }));
  expect(browser.getByName?.('option:local', 'lang')).toBe('en');
  expect(browser.getByName?.('load_recent_peers')).toBe('');
  expect(browser.onRegisteredEvent).toHaveBeenCalledWith(JSON.stringify({
    name: 'load_recent_peers', peers: JSON.stringify([{ id: '123', ...info, alias: '' }]),
  }));
  expect(browser.dialog).not.toHaveBeenCalled();
});

test('a video session reports unavailable decoders when it starts', async () => {
  await cryptoReady();
  const browser = makeBrowser();
  const events: Record<string, string>[] = [];
  browser.onGlobalEvent = (value) => events.push(JSON.parse(value));
  await installBridge(browser);
  expect(browser.setByName?.('session_add_sync', '{"id":"123","sessionId":"no-decoder"}')).toBe('');
  browser.setByName?.('session_start', '{"sessionId":"no-decoder"}');
  await new Promise<void>((resolve) => setImmediate(resolve));
  expect(events).toContainEqual(expect.objectContaining({
    name: 'msgbox', title: 'Connection Error', text: 'This browser cannot decode remote video',
  }));
  browser.setByName?.('session_close', 'no-decoder');
});

test.each(['idle', 'video'])('only the current video attempt connects after a shared probe started by %s', async (first) => {
  await cryptoReady();
  const browser = makeBrowser();
  const events = new EventTarget();
  const idle = jest.fn((_callback: () => void) => 1);
  Object.assign(browser, { addEventListener: events.addEventListener.bind(events), requestIdleCallback: idle });
  const decoder = globalThis.VideoDecoder;
  const socket = globalThis.WebSocket;
  let finish!: (result: { supported: boolean }) => void;
  const pending = new Promise<{ supported: boolean }>((resolve) => { finish = resolve; });
  const probe = jest.fn(() => pending);
  const connect = jest.fn(() => { throw new Error('Test socket closed'); });
  const start = async (sessionId: string, options = {}) => {
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ id: 'host', sessionId, ...options }))).toBe('');
    browser.setByName?.('session_start', JSON.stringify({ sessionId }));
    await new Promise<void>((resolve) => setImmediate(resolve));
  };
  try {
    globalThis.VideoDecoder = { isConfigSupported: probe } as unknown as typeof VideoDecoder;
    globalThis.WebSocket = connect as unknown as typeof WebSocket;
    await installBridge(browser);
    await start('files', { isFileTransfer: true });
    await start('terminal', { isTerminal: true });
    expect(probe).not.toHaveBeenCalled();
    expect(connect).toHaveBeenCalledTimes(2);
    connect.mockClear();
    expect(idle).not.toHaveBeenCalled();
    events.dispatchEvent(new Event('flutter-first-frame'));
    events.dispatchEvent(new Event('flutter-first-frame'));
    expect(idle).toHaveBeenCalledTimes(1);
    expect(probe).not.toHaveBeenCalled();
    const warm = idle.mock.calls[0][0];
    if (first === 'idle') warm();
    else await start('desktop');
    await new Promise<void>((resolve) => setImmediate(resolve));
    const firstProbeCount = probe.mock.calls.length;
    expect(firstProbeCount).toBeGreaterThan(0);
    if (first === 'idle') await start('desktop');
    else warm();
    await start('camera', { isViewCamera: true, login_method: 'hardware-kvm-view' });
    expect(connect).not.toHaveBeenCalled();
    finish({ supported: true });
    await new Promise<void>((resolve) => setImmediate(resolve));
    expect(connect).toHaveBeenCalledTimes(1);
    expect(JSON.parse(browser.getByName?.('alternative_codecs') ?? '{}').vp9).toBe(true);
    browser.setByName?.('reconnect', '', null, 'camera');
    await new Promise<void>((resolve) => setImmediate(resolve));
    expect(connect).toHaveBeenCalledTimes(2);
    expect(probe).toHaveBeenCalledTimes(firstProbeCount);
  } finally {
    browser.setByName?.('session_close', 'camera');
    globalThis.VideoDecoder = decoder;
    globalThis.WebSocket = socket;
  }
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

test('draft API settings leave the active server and revision intact', async () => {
  const browser = makeBrowser();
  browser.localStorage.setItem('api-server', 'https://current.test/tenant');
  await installBridge(browser);
  const revision = browser.getByName?.('account_scope_revision');
  const preview = (args: unknown[]) => JSON.parse(browser.getByName?.('preview_api_server', JSON.stringify(args)) ?? '');
  expect(preview(['http://draft.test/tenant/', 'ignored.test'])).toEqual({ url: 'http://draft.test/tenant' });
  expect(preview(['', 'wss://draft.test/ws/id'])).toEqual({ url: 'https://draft.test' });
  expect(preview(['', ''])).toEqual({ url: 'https://admin.rustdesk.com' });
  expect(preview(['https://draft.test?token=sensitive', ''])).toEqual({ error: 'Invalid API server address' });
  expect(preview(['one argument'])).toEqual({ error: 'Expected API and ID server addresses' });
  expect(browser.getByName?.('account_scope_revision')).toBe(revision);
  expect(browser.getByName?.('api_server')).toBe('https://current.test/tenant');
  expect(browser.localStorage.getItem('custom-rendezvous-server')).toBeNull();
});

test('startup loads the saved language and a language switch notifies Flutter when ready', async () => {
  const browser = makeBrowser();
  const events = new EventTarget();
  Object.assign(browser, { addEventListener: events.addEventListener.bind(events) });
  browser.localStorage.setItem('option:local:lang', 'es');
  browser.fetch = jest.fn()
    .mockResolvedValueOnce(Response.json({ 'Connection Error': 'Error de conexión' }))
    .mockResolvedValueOnce(Response.json({ 'Connection Error': 'Verbindungsfehler' }))
    .mockResolvedValueOnce(Response.json({ 'Connection Error': 'Erreur de connexion' }));
  const read = () => browser.getByName?.('translate', JSON.stringify({ locale: 'en', text: 'Connection Error' }));
  await installBridge(browser);
  expect(read()).toBe('Error de conexión');
  await new Promise<void>((resolve) => {
    expect(browser.setByName?.('option:local', '{"name":"lang","value":"de"}', resolve)).toBe(true);
  });
  expect(read()).toBe('Verbindungsfehler');
  await browser.init?.();
  browser.localStorage.setItem('option:local:lang', 'fr');
  events.dispatchEvent(Object.assign(new Event('storage'), { key: 'option:local:lang' }));
  await new Promise<void>((resolve) => setImmediate(resolve));
  expect(read()).toBe('Erreur de connexion');
  expect(browser.getByName?.('license_notices_url')).toBe('https://controller.example/webui/js/dist/LICENSES.txt');
});

test('recent address-book export keeps metadata, hash, changed IDs and delayed writes in the authorized account', async () => {
  const browser = makeBrowser();
  const settings = new BrowserSettings(browser.localStorage, browser.crypto);
  settings.set('api-server', 'https://account.test/tenant');
  const network = { rendezvous: '', relay: '', key: '', websocketPort: '' };
  const scope = new AccountScope(settings, browser.location, () => network);
  const signIn = (token: string) => {
    expect(scope.rememberIssued(scope.begin(), token)).toBe(true);
    expect(scope.save(token)).toBe(true);
  };
  signIn('first-test-account');
  await installBridge(browser);
  const oldRevision = browser.getByName?.('account_scope_revision');
  const firstOwner = scope.recentPeerOwner();
  const ref = { username: 'User', hostname: 'Host', platform: 'Linux' };
  const hash = `${'A'.repeat(43)}=`;
  settings.storeRecentPeer('remote', {
    info: { ...ref, unrelated: 'internal data' }, tm: 1, alias: 'Remote', password: hash,
    password_salt: 'non-exported salt', addressBookAliasOwner: firstOwner,
    addressBookPasswordOwner: firstOwner, secret: 'internal data',
  }, firstOwner);
  settings.storeRecentPeer('legacy', { info: ref, tm: 2, password: hash }, '');
  settings.storeRecentPeer('no-hash', { info: ref, tm: 3, password: hash }, firstOwner);
  const exportPeers = (revision: string | undefined, filter: string[]) => JSON.parse(browser.getByName?.(
    'load_recent_peers_for_ab', JSON.stringify({ revision, filter })) ?? '');
  expect(browser.getByName?.('peer_exists', 'legacy')).toBe('true');
  expect(browser.getByName?.('peer_exists', 'missing')).toBe('false');
  expect(exportPeers(oldRevision, ['remote'])).toEqual([{ id: 'remote', ...ref, alias: 'Remote', hash }]);
  expect(exportPeers(oldRevision, [])).toEqual([
    { id: 'no-hash', ...ref, alias: '' }, { id: 'remote', ...ref, alias: 'Remote', hash },
  ]);
  const rename = (value: string, revision?: string) => browser.setByName?.('option:peer',
    JSON.stringify({ id: 'remote', name: 'alias', value, revision }));
  rename('Changed by A', oldRevision);
  expect(browser.getByName?.('new_stored_peers', 'retired')).toBe('[]');
  expect(browser.getByName?.('new_stored_peers', oldRevision)).toBe('["remote"]');
  expect(browser.getByName?.('new_stored_peers', oldRevision)).toBe('[]');

  let finish!: (response: Response) => void;
  browser.fetch = jest.fn(() => new Promise<Response>((resolve) => { finish = resolve; }));
  const oldWrite = new Promise((resolve) => browser.setByName?.('account_http', JSON.stringify({
    url: 'https://account.test/tenant/api/ab/peer/update/old-book', method: 'put',
    revision: oldRevision, header: JSON.stringify({ Authorization: 'Bearer first-test-account' }),
    body: JSON.stringify(exportPeers(oldRevision, ['remote'])[0]),
  }), (value: string | null) => resolve(value)));
  expect(browser.fetch).toHaveBeenCalledTimes(1);
  signIn('second-test-account');
  const newRevision = browser.getByName?.('account_scope_revision');
  expect(newRevision).not.toBe(oldRevision);
  expect(exportPeers(oldRevision, [])).toEqual([]);
  expect(exportPeers(newRevision, [])).toEqual([]);
  expect(browser.getByName?.('peer_exists', 'remote')).toBe('true');
  const fresh = { ...ref, hostname: 'Fresh host' };
  settings.storeRecentPeer('remote', { ...settings.getPeer('remote'), tm: 4, info: fresh }, scope.recentPeerOwner());
  expect(exportPeers(newRevision, ['remote'])).toEqual([{ id: 'remote', ...fresh, alias: '' }]);
  rename('Stale rename', oldRevision);
  expect(settings.getPeer('remote')?.alias).toBe('Changed by A');
  rename('Copied local alias');
  expect(exportPeers(newRevision, ['remote'])).toEqual([{ id: 'remote', ...fresh, alias: '' }]);
  rename('Renamed by B', newRevision);
  expect(exportPeers(newRevision, ['remote'])).toEqual([{ id: 'remote', ...fresh, alias: 'Renamed by B' }]);
  browser.setByName?.('save_ab', 'current cache', newRevision);
  finish(new Response('', { status: 200 }));
  expect(await oldWrite).toBeNull();
  browser.setByName?.('save_ab', 'retired cache', oldRevision);
  expect(settings.get('ab')).toBe('current cache');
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
    browser.setByName?.('option:toggle', 'collapse_toolbar', null, 'current');
    expect(browser.getByName?.('option:toggle', 'collapse_toolbar', 'current')).toBe('true');
    browser.setByName?.('session_close', 'current');
    await installBridge(browser);
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ id: 'next-host', sessionId: 'reloaded' }))).toBe('');
    expect(browser.getByName?.('option:toggle', 'collapse_toolbar', 'reloaded')).toBe('true');
    browser.setByName?.('option:toggle', 'collapse_toolbar', null, 'reloaded');
    expect(browser.getByName?.('option:toggle', 'collapse_toolbar', 'reloaded')).toBe('false');
    expect(browser.dialog).not.toHaveBeenCalled();
  } finally {
    globalThis.VideoDecoder = decoder;
  }
});

test('the toolbar can be hidden and restored per peer across reloads', async () => {
  const decoder = globalThis.VideoDecoder;
  globalThis.VideoDecoder = {
    isConfigSupported: async () => ({ supported: true }),
  } as unknown as typeof VideoDecoder;
  try {
    const browser = makeBrowser();
    const open = (id: string, sessionId: string) => {
      expect(browser.setByName?.('session_add_sync', JSON.stringify({ id, sessionId }))).toBe('');
    };
    const hidden = (sessionId: string) => browser.getByName?.('option:toggle', 'hide-toolbar', sessionId);
    const toggle = (sessionId: string) => browser.setByName?.('option:toggle', 'hide-toolbar', null, sessionId);
    await installBridge(browser);
    open('first-host', 'initial');
    expect(hidden('initial')).toBe('false');
    toggle('initial');
    expect(hidden('initial')).toBe('true');
    browser.setByName?.('session_close', 'initial');
    await installBridge(browser);
    open('next-host', 'other-peer');
    expect(hidden('other-peer')).toBe('false');
    open('first-host', 'reloaded');
    expect(hidden('reloaded')).toBe('true');
    toggle('reloaded');
    expect(hidden('reloaded')).toBe('false');
    expect(browser.dialog).not.toHaveBeenCalled();
    browser.setByName?.('session_close', 'reloaded');
  } finally {
    globalThis.VideoDecoder = decoder;
  }
});

test('Cursor and input preferences survive a reload for the selected peer', async () => {
  const decoder = globalThis.VideoDecoder;
  globalThis.VideoDecoder = { isConfigSupported: async () => ({ supported: true }) } as unknown as typeof VideoDecoder;
  const browser = makeBrowser();
  const toggles = ['zoom-cursor', 'allow_swap_key', 'swap-left-right-mouse'];
  const open = (id: string) => {
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ id, sessionId: 'remote' }))).toBe('');
  };
  const saveReverse = (value: string) => {
    browser.setByName?.('option:session', JSON.stringify({ name: 'reverse_mouse_wheel', value }), null, 'remote');
  };
  const read = () => [
    ...toggles.map((name) => browser.getByName?.('option:toggle', name, 'remote')),
    browser.getByName?.('option:session', 'reverse_mouse_wheel', 'remote'),
  ];
  try {
    await installBridge(browser);
    open('first-host');
    for (const name of toggles) browser.setByName?.('option:toggle', name, null, 'remote');
    saveReverse('Y');
    expect(read()).toEqual(['true', 'true', 'true', 'Y']);
    browser.setByName?.('session_close', 'remote');
    await installBridge(browser);
    open('next-host');
    expect(read()).toEqual(['false', 'false', 'false', '']);
    saveReverse('N');
    open('first-host');
    expect(read()).toEqual(['true', 'true', 'true', 'Y']);
    open('next-host');
    expect(read()).toEqual(['false', 'false', 'false', 'N']);
    expect(browser.dialog).not.toHaveBeenCalled();
  } finally {
    browser.setByName?.('session_close', 'remote');
    globalThis.VideoDecoder = decoder;
  }
});

test.each(['', 'Y'])('View Mode restores the saved clipboard preference %j on exit', async (saved) => {
  const decoder = globalThis.VideoDecoder;
  globalThis.VideoDecoder = { isConfigSupported: async () => ({ supported: true }) } as unknown as typeof VideoDecoder;
  const send = jest.spyOn(BrowserSession.prototype, 'send');
  const browser = makeBrowser();
  const toggle = (name: string) => browser.setByName?.('option:toggle', name, null, 'remote');
  const { Yes, No } = OptionMessage_BoolOption;
  const expectClipboardOption = (disabled: OptionMessage_BoolOption) => {
    expect(send).toHaveBeenLastCalledWith({ $case: 'misc', value: { union: {
      $case: 'option', value: expect.objectContaining({ disable_clipboard: disabled }),
    } } });
  };
  try {
    browser.localStorage.setItem('peers', JSON.stringify({ host: { 'disable-clipboard': saved } }));
    await installBridge(browser);
    expect(browser.setByName?.('session_add_sync', '{"id":"host","sessionId":"remote"}')).toBe('');
    toggle('view-only');
    expectClipboardOption(Yes);
    toggle('disable-clipboard');
    toggle('view-only');
    expectClipboardOption(saved ? Yes : No);
    expect(browser.getByName?.('option:session', 'disable-clipboard', 'remote')).toBe(saved);
  } finally {
    browser.setByName?.('session_close', 'remote');
    send.mockRestore();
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
  const video = new BrowserVideo(makeBrowser(), { native: emptyDecoders(), software: emptyDecoders() }, jest.fn(), error, jest.fn());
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

test('hardware KVM display toggles last for the current session only', async () => {
  const decoder = globalThis.VideoDecoder;
  globalThis.VideoDecoder = { isConfigSupported: async () => ({ supported: true }) } as unknown as typeof VideoDecoder;
  const browser = makeBrowser();
  const open = (sessionId: string) => browser.setByName?.('session_add_sync', JSON.stringify({
    id: 'camera-host', sessionId, isViewCamera: true, login_method: 'hardware-kvm-view',
  }));
  const localOptions = ['show-quality-monitor', 'i444'];
  try {
    await installBridge(browser);
    expect(open('first')).toBe('');
    for (const option of localOptions) {
      browser.setByName?.('option:toggle', option, null, 'first');
      expect(browser.getByName?.('option:toggle', option, 'first')).toBe('true');
    }
    browser.setByName?.('option:session', 'codec-preference', 'vp8', 'first');
    expect(browser.getByName?.('option:session', 'codec-preference', 'first')).toBe('auto');
    expect(browser.localStorage.getItem('peers')).toBeNull();
    expect(open('replacement')).toBe('');
    for (const option of localOptions) expect(browser.getByName?.('option:toggle', option, 'replacement')).toBe('false');
  } finally {
    browser.setByName?.('session_close', 'replacement');
    globalThis.VideoDecoder = decoder;
  }
});

test('installBridge redeems console handoff hash before runtimeReady resolves and strips it from URL', async () => {
  const browser = makeBrowser();
  const replaceState = jest.fn();
  const fetch = jest.fn(async () => new Response(JSON.stringify({
    access_token: 'console-session-token',
    user: { name: 'admin', email: 'admin@example.org', status: 1, is_admin: true },
    issuer: 'https://rd.example.test:21111',
    rendezvous: 'wss://rd.example.test:21111/ws/id',
    relay: 'wss://rd.example.test:21111/ws/relay',
    key: 'A'.repeat(43) + '=',
  })));
  Object.assign(browser, {
    location: new URL('https://rd.example.test:21111/webui/#handoff=one-time-code') as unknown as Location,
    history: { replaceState } as unknown as History,
    fetch,
  });

  await installBridge(browser);

  expect(replaceState).toHaveBeenCalledWith(null, '', '/webui/');
  expect(fetch).toHaveBeenCalledWith('https://rd.example.test:21111/api/webclient/handoff/redeem', expect.objectContaining({
    method: 'POST',
    body: JSON.stringify({ code: 'one-time-code' }),
  }));
  expect(browser.getByName?.('option:local', 'access_token')).toBe('console-session-token');
  expect(JSON.parse(browser.getByName?.('option:local', 'user_info') ?? '{}')).toMatchObject({ name: 'admin' });
});

test('Flutter starts after ten seconds without accepting a late handoff token', async () => {
  const browser = makeBrowser();
  browser.location.hash = '#handoff=one-time-code';
  browser.fetch = async (_, options) => ({
    ok: true,
    text: () => new Promise<string>((resolve) => {
      options?.signal?.addEventListener('abort', () => resolve('{"access_token":"late"}'));
    }),
  } as Response);
  jest.useFakeTimers();
  try {
    void installBridge(browser);
    void browser.init?.();
    await jest.advanceTimersByTimeAsync(9_999);
    expect(browser.onInitFinished).not.toHaveBeenCalled();
    await jest.advanceTimersByTimeAsync(1);
    expect(browser.onInitFinished).toHaveBeenCalledTimes(1);
    expect(browser.getByName?.('option:local', 'access_token')).toBe('');
  } finally {
    jest.useRealTimers();
  }
});
