import { AccountHttp } from './account_http';
import { AccountScope } from './account_scope';
import { loadNetworkDefaults, parseNetworkDefaults } from './network_defaults';
import { BrowserSettings } from './settings';

const login = {
  url: 'https://account.test/tenant/api/login', method: 'post', header: '{}', login: true,
  body: JSON.stringify({ type: 'account', username: 'guest', password: 'disposable' }),
};

function accountLogin(scope: AccountScope, data = login) {
  return { ...data, revision: String(scope.revision) };
}

function accountFixture() {
  const items = new Map<string, string>([
    ['api-server', 'https://account.test/tenant'],
    ['option:local:access_token', 'unscoped-old-token'],
  ]);
  const settings = new BrowserSettings({
    getItem: (key: string) => items.get(key) ?? null,
    setItem: (key: string, value: string) => items.set(key, value),
  } as unknown as Storage, globalThis.crypto);
  const network = { rendezvous: 'wss://remote.test/tenant/ws/id', relay: '', websocketPort: '', key: 'public-key' };
  const onChanged = jest.fn();
  const scope = new AccountScope(settings, new URL('https://web.test/webui/') as unknown as Location, () => network, onChanged);
  return { items, settings, network, scope, onChanged };
}

test('only this successful account login can authorize the configured API base and rendezvous', async () => {
  const { items, settings, network, scope } = accountFixture();
  const fetch = jest.fn(async () => new Response(JSON.stringify({ type: 'access_token', access_token: 'issued-token' })));
  const client = new AccountHttp({ fetch } as unknown as Window, scope);
  expect(scope.token()).toBe('');
  expect(scope.save('unscoped-old-token')).toBe(false);
  await client.request(accountLogin(scope));
  expect(scope.save('different-token')).toBe(false);
  expect(scope.save('issued-token')).toBe(true);
  expect(scope.rendezvousToken(new URL(network.rendezvous))).toBe('issued-token');
  expect(scope.rendezvousToken(new URL('wss://remote.test/other/ws/id'))).toBe('');
  const header = JSON.stringify({ Authorization: 'Bearer issued-token' });
  await expect(client.request({ url: 'https://account.test/other/api/currentUser', method: 'post', header }))
    .rejects.toThrow('account server changed');
  expect(fetch).toHaveBeenCalledTimes(1);
  const previous = scope.authority();
  settings.set('api-server', 'https://account.test/other');
  expect(scope.clearOnChange(previous)).toBe(true);
  expect(scope.token()).toBe('');
  expect(items.get('option:local:access_token')).toBe('');
});

test('a response from a retired sign-in cannot bind a token', async () => {
  const { scope } = accountFixture();
  let finish!: (response: Response) => void;
  const fetch = jest.fn(() => new Promise((resolve) => { finish = resolve; }));
  const client = new AccountHttp({ fetch } as unknown as Window, scope);
  const retired = accountLogin(scope);
  scope.cancelAttempt();
  await expect(client.request(retired)).rejects.toThrow('account server changed');
  expect(fetch).not.toHaveBeenCalled();

  const request = client.request(accountLogin(scope));
  scope.cancelAttempt();
  finish(new Response(JSON.stringify({ type: 'access_token', access_token: 'late' })));
  await expect(request).rejects.toThrow('account server changed');
  expect(scope.save('late')).toBe(false);
});

test('deployment defaults allow only public endpoint settings and reject insecure URLs and queries', () => {
  const key = 'A'.repeat(43) + '=';
  const config = { 'custom-rendezvous-server': 'wss://remote.test/webui/ws/id', key };
  expect(parseNetworkDefaults(JSON.stringify(config))).toEqual(config);
  for (const options of [
    { ...config, 'access_token': 'secret' },
    { ...config, 'custom-rendezvous-server': 'ws://remote.test/ws/id' },
    { ...config, 'api-server': 'https://account.test/api?token=secret' },
    { ...config, 'api-server': 'https://account.test/api?' },
    { ...config, 'api-server': 'https://account.test/api#' },
  ]) {
    expect(() => parseNetworkDefaults(JSON.stringify(options))).toThrow('Check the TcDesk Web network.json settings');
  }
});

test('a delayed authenticated response cannot reset the succeeding account', async () => {
  const { scope } = accountFixture();
  expect(scope.rememberIssued(scope.begin(), 'previous-token')).toBe(true);
  expect(scope.save('previous-token')).toBe(true);
  let finish!: (response: Response) => void;
  const client = new AccountHttp({ fetch: () => new Promise((resolve) => { finish = resolve; }) } as unknown as Window, scope);
  const request = client.request({
    url: 'https://account.test/tenant/api/currentUser', method: 'post',
    header: JSON.stringify({ Authorization: 'Bearer previous-token' }), revision: String(scope.revision),
  });
  expect(scope.rememberIssued(scope.begin(), 'current-token')).toBe(true);
  expect(scope.save('current-token')).toBe(true);
  finish(new Response('', { status: 401 }));
  await expect(request).rejects.toThrow('account server changed');
  expect(scope.token()).toBe('current-token');
});

test('verification continues only the original account challenge', async () => {
  const { scope, network, settings } = accountFixture();
  const challenge = { type: 'email_check', secret: 'challenge-from-issuer', user: { name: 'guest' } };
  const fetch = jest.fn<Promise<Response>, []>()
    .mockResolvedValueOnce(new Response(JSON.stringify(challenge)))
    .mockResolvedValueOnce(new Response(JSON.stringify({ type: 'access_token', access_token: 'verified-token' })))
    .mockResolvedValueOnce(new Response(JSON.stringify(challenge)));
  const client = new AccountHttp({ fetch } as unknown as Window, scope);
  await client.request(accountLogin(scope));
  const verification = { ...login, body: JSON.stringify({
    type: 'email_code', username: 'guest', verificationCode: '654321', secret: 'challenge-from-issuer',
  }) };
  await client.request(accountLogin(scope, verification));
  expect(scope.save('verified-token')).toBe(true);
  await client.request(accountLogin(scope));
  const original = scope.authority();
  network.rendezvous = 'wss://remote.test/other/ws/id';
  expect(scope.clearOnChange(original)).toBe(true);
  await expect(client.request(accountLogin(scope, verification))).rejects.toThrow('account server changed');

  settings.set('api-server', 'https://account.test/tenant?');
  await expect(client.request(accountLogin(scope, { ...login, url: 'https://account.test/tenant?/api/login' }))).rejects.toThrow('account server changed');
  expect(fetch).toHaveBeenCalledTimes(3);
});

test('network defaults stop reading oversized responses without Content-Length', async () => {
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new Uint8Array(4096));
      controller.enqueue(new Uint8Array(4097));
      controller.close();
    },
  });
  const browser = {
    document: { baseURI: 'https://web.test/webui/' },
    location: { origin: 'https://web.test' },
    fetch: async () => new Response(body),
  } as unknown as Window;
  await expect(loadNetworkDefaults(browser)).rejects.toThrow('Check the TcDesk Web network.json settings');
});

test('account replacement clears old caches and another tab keeps the successor cache', () => {
  const { settings, scope, onChanged } = accountFixture();
  expect(scope.rememberIssued(scope.begin(), 'first-account')).toBe(true);
  expect(scope.save('first-account')).toBe(true);
  settings.set('ab', 'first address book');
  settings.set('group', 'first groups');
  settings.set('option:local:user_info', 'first account');
  const original = scope.revision;
  const credential = settings.object('web-account-credential');
  expect(scope.rememberIssued(scope.begin(), 'second-account')).toBe(true);
  expect(scope.save('second-account')).toBe(true);
  expect(settings.get('ab')).toBe('');
  expect(settings.get('group')).toBe('');
  expect(settings.get('option:local:user_info')).toBe('');
  expect(scope.revision).toBeGreaterThan(original);

  const beforeOtherTab = scope.revision;
  settings.set('web-account-credential', JSON.stringify({ ...credential, token: 'other-tab-account' }));
  settings.set('ab', 'other tab address book');
  expect(scope.revision).toBeGreaterThan(beforeOtherTab);
  expect(settings.get('ab')).toBe('other tab address book');
  expect(onChanged).toHaveBeenCalledTimes(3);
});

test('console handoff binds token only for matching authority and clears stale caches', () => {
  const { settings, scope } = accountFixture();
  const authority = scope.authority()!;
  settings.set('ab', 'stale address book');
  expect(scope.applyHandoff({ ...authority, issuer: 'https://other.test' }, 'handoff-token')).toBe(false);
  expect(scope.token()).toBe('');
  expect(scope.applyHandoff(authority, 'handoff-token')).toBe(true);
  expect(scope.token()).toBe('handoff-token');
  expect(settings.get('ab')).toBe('');
});
