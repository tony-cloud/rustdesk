import sha256 from 'fast-sha256';
import { relayEndpoint } from './endpoints';
import { cryptoReady, SessionCipher, sodium, splitSessionKeys } from './crypto';
import { Chroma, DisplayInfo, type FileAction, type FileResponse, FileType, HardwareKvmInput, ImageQuality, KeyEvent, KvmStatus, KvmStatus_Capture, KvmStatus_Input, LoginRequest, LoginResponse, Message, OptionMessage_BoolOption, type PeerInfo, PermissionInfo_Permission, SupportedDecoding, SupportedEncoding, VideoFrame as WireVideoFrame } from './generated/message';
import { ConnType, IdPk, RelayResponse, RendezvousMessage } from './generated/rendezvous';
import { challengePassword, saltedPassword } from './peer_auth';
import { BrowserSettings } from './settings';
import type { BrowserGrant } from './trusted_devices';
import type { RuntimeWindow } from './bridge';

const mockBrowserGrant = jest.fn(jest.requireActual<typeof import('./trusted_devices')>('./trusted_devices').browserGrant);
jest.doMock('./trusted_devices', () => ({ browserGrant: mockBrowserGrant }));
const { BrowserSession } = jest.requireActual<typeof import('./connection')>('./connection');
type BrowserSession = InstanceType<typeof BrowserSession>;

const peerId = 'test-host';
const salt = 'deploy-salt';
const challenge = 'per-connection';
const rootSocket = globalThis.WebSocket;

afterEach(() => { globalThis.WebSocket = rootSocket; });

interface TrustPeer {
  supported: boolean;
  issued: Uint8Array;
  onCode: (code: string, trust: boolean) => void;
}

function pair(signedId: string, exchangeVersion: number, onLogin: (login: LoginRequest) => void, approval = false,
  cameraStatus?: KvmStatus | null, terminalPeer?: Partial<PeerInfo> | string, trust?: TrustPeer,
  managed?: { offer: (key: Uint8Array) => string; success: Uint8Array; deny?: boolean },
  accountToken = managed ? 'account-token' : '') {
  const server = sodium.crypto_sign_keypair();
  const host = sodium.crypto_sign_keypair();
  const ephemeral = sodium.crypto_box_keypair();
  let relayConnections = 0;
  let clientKeyVersion: number | undefined;
  let clientCode = '';
  const hardwareInputs: HardwareKvmInput[] = [];
  let ordinaryInputs = 0;
  const decodingUpdates: SupportedDecoding[] = [];
  const fileActions: FileAction['union'][] = [];
  let sendFromPeer: ((union: NonNullable<Message['union']>) => number) | undefined;
  const signedHost = sodium.crypto_sign(IdPk.encode(IdPk.fromPartial({ id: signedId, pk: host.publicKey })).finish(), server.privateKey);

  class Socket extends EventTarget {
    static OPEN = 1;
    readyState = 0;
    bufferedAmount = 0;
    private cipher?: SessionCipher;
    private paired = false;

    constructor(private url: URL) {
      super();
      if (url.pathname === '/ws/relay') relayConnections += 1;
      queueMicrotask(() => { this.readyState = 1; this.dispatchEvent(new Event('open')); });
    }

    send(data: Uint8Array): void {
      if (this.url.pathname === '/ws/id') {
        const request = RendezvousMessage.decode(data).union;
        expect(request?.$case).toBe('punch_hole_request');
        if (request?.$case === 'punch_hole_request') expect(request.value.token).toBe(accountToken);
        this.reply(RendezvousMessage.encode({ union: { $case: 'relay_response', value: RelayResponse.fromPartial({
          uuid: '99999999-8888-4777-8666-555555555555', union: { $case: 'pk', value: signedHost },
        }) } }).finish());
      } else if (!this.paired) {
        expect(RendezvousMessage.decode(data).union?.$case).toBe('request_relay');
        this.paired = true;
        const identity = IdPk.fromPartial({ id: peerId, pk: ephemeral.publicKey, kx_version: exchangeVersion });
        this.message({ $case: 'signed_id', value: { id: sodium.crypto_sign(IdPk.encode(identity).finish(), host.privateKey) } });
      } else if (!this.cipher) {
        const message = Message.decode(data).union;
        if (message?.$case !== 'public_key') throw new Error('Expected the client key exchange response');
        const { asymmetric_value, symmetric_value, kx_version } = message.value;
        clientKeyVersion = kx_version;
        const master = sodium.crypto_box_open_easy(symmetric_value, new Uint8Array(24), asymmetric_value, ephemeral.privateKey);
        if (kx_version) {
          const { initiator, responder } = splitSessionKeys(master, {
            initiatorKey: asymmetric_value, responderKey: ephemeral.publicKey, advertised: exchangeVersion, selected: kx_version,
          });
          this.cipher = new SessionCipher(responder, initiator);
        } else {
          this.cipher = new SessionCipher(master);
        }
        sendFromPeer = (union) => this.message(union);
        this.message({ $case: 'hash', value: { salt, challenge: managed?.offer(host.publicKey) ?? challenge } });
      } else {
        const request = Message.decode(this.cipher.open(data)).union;
        if (request?.$case === 'login_request') {
          onLogin(request.value);
          if (managed) {
            if (request.value.remember_v2.length) this.message({ $case: 'login_response', value: LoginResponse.fromPartial({
              union: { $case: 'error', value: managed.deny && relayConnections === 1
                ? 'Remembered connection denied. Enter the host password again.' : '2FA Required' },
            }) });
            return;
          }
          if (terminalPeer) {
            this.message({ $case: 'login_response', value: LoginResponse.fromPartial({
              union: typeof terminalPeer === 'string' ? { $case: 'error', value: terminalPeer }
                : { $case: 'peer_info', value: terminalPeer },
            }) });
            return;
          }
          if (cameraStatus !== undefined) {
            const display = DisplayInfo.fromPartial({ name: 'KVM camera', width: 1280, height: 720 });
            this.message({ $case: 'login_response', value: LoginResponse.fromPartial({
              union: { $case: 'peer_info', value: { hostname: peerId, username: 'Tester', current_display: 0, displays: [display], hardware_kvm: cameraStatus ?? undefined } },
            }) });
            return;
          }
          if (approval) {
            this.message({ $case: 'login_response', value: LoginResponse.fromPartial({
              union: { $case: 'peer_info', value: { hostname: peerId, username: 'Tester', current_display: 0, displays: [] } },
            }) });
            this.message({ $case: 'misc', value: { union: { $case: 'close_reason', value: 'Remote desktop is offline' } } });
            return;
          }
          const goodPassword = challengePassword(saltedPassword('correct', salt), challenge);
          const valid = sodium.memcmp(request.value.password, goodPassword);
          this.message({ $case: 'login_response', value: LoginResponse.fromPartial({
            enable_trusted_devices: true, trusted_device_v2_supported: trust?.supported,
            union: { $case: 'error', value: valid ? '2FA Required' : 'Wrong Password' },
          }) });
        } else if (request?.$case === 'hardware_kvm_input') {
          hardwareInputs.push(request.value);
        } else if (request?.$case === 'key_event') {
          ordinaryInputs++;
        } else if (request?.$case === 'file_action') {
          fileActions.push(request.value.union);
        } else if (request?.$case === 'misc' && request.value.union?.$case === 'option') {
          const decoding = request.value.union.value.supported_decoding;
          if (decoding) decodingUpdates.push(decoding);
        } else if (request?.$case === 'auth_2fa') {
          clientCode = request.value.code;
          expect(request.value.hwid).toHaveLength(0);
          if (trust) {
            trust.onCode(clientCode, request.value.trust_this_device);
            if (clientCode === '000000') {
              this.message({ $case: 'login_response', value: LoginResponse.fromPartial({
                trusted_device_v2_supported: trust.supported, union: { $case: 'error', value: 'Wrong 2FA Code' },
                trusted_device_v2_token: trust.issued,
              }) });
              return;
            }
            const accepted = LoginResponse.fromPartial({
              trusted_device_v2_supported: trust.supported, trusted_device_v2_token: trust.issued,
              union: { $case: 'peer_info', value: { hostname: peerId } },
            });
            this.message({ $case: 'login_response', value: accepted });
            this.message({ $case: 'login_response', value: accepted });
            return;
          }
          expect(request.value.trust_this_device).toBe(false);
          this.message({ $case: 'login_response', value: LoginResponse.fromPartial({
            remember_v2: managed?.success,
            union: { $case: 'peer_info', value: { hostname: peerId, username: 'Tester', current_display: 0, displays: [] } },
          }) });
        }
      }
    }

    close(): void {
      this.readyState = 3;
      this.cipher?.close();
      this.dispatchEvent(new Event('close'));
    }

    private message(union: NonNullable<Message['union']>): number {
      const packet = Message.encode({ union }).finish();
      this.reply(this.cipher?.seal(packet) ?? packet);
      return packet.byteLength;
    }

    private reply(bytes: Uint8Array): void {
      queueMicrotask(() => this.dispatchEvent(new MessageEvent('message', { data: new Uint8Array(bytes).buffer })));
    }
  }

  globalThis.WebSocket = Socket as unknown as typeof WebSocket;
  return {
    key: sodium.to_base64(server.publicKey, sodium.base64_variants.ORIGINAL),
    stats: () => ({ relayConnections, clientKeyVersion, clientCode }),
    hardwareInputs: () => hardwareInputs,
    ordinaryInputs: () => ordinaryInputs,
    decodingUpdates,
    fileActions,
    sendFromPeer: (union: NonNullable<Message['union']>) => {
      if (!sendFromPeer) throw new Error('The signed peer session is unavailable');
      return sendFromPeer(union);
    },
  };
}

test.each(['confirmed', 'wrong confirmation', 'different host key', 'different issuer', 'other attempt', 'account changed', 'no grant', 'host denied',
  'authority ahead', 'authority behind', 'too old', 'too far ahead'])(
  'the browser uses one managed grant for the verified file session (%s)', async (scenario) => {
    await cryptoReady();
    const { installBridge } = jest.requireActual<typeof import('./bridge')>('./bridge');
    const issuer = 'https://account.test';
    const clockOffset = new Map([
      ['authority ahead', 600], ['authority behind', -600], ['too old', -700], ['too far ahead', 700],
    ]).get(scenario) ?? 0;
    const confirmed = scenario === 'confirmed' || Math.abs(clockOffset) === 600;
    const managementId = crypto.randomUUID();
    const base64 = (bytes: Uint8Array) => sodium.to_base64(bytes, sodium.base64_variants.ORIGINAL);
    const decode = (input: string) => sodium.from_base64(input, sodium.base64_variants.ORIGINAL);
    const encode = (data: unknown) => sodium.from_string(JSON.stringify(data));
    const url64 = (bytes: Uint8Array) => sodium.to_base64(bytes, sodium.base64_variants.URLSAFE_NO_PADDING);
    const nonce = () => url64(sodium.randombytes_buf(32));
    let advertised = '';
    const login = jest.fn<void, [LoginRequest]>();
    const peer = pair(peerId, 1, login, false, undefined, undefined, undefined, {
      deny: scenario === 'host denied',
      offer: (key) => advertised = 'TC2.' + url64(encode({
        authority: scenario === 'different issuer' ? 'https://other.test' : issuer,
        peer_id: peerId, peer_guid: crypto.randomUUID(), enrollment_id: crypto.randomUUID(),
        peer_public_key: base64(scenario === 'different host key' ? sodium.crypto_sign_keypair().publicKey : key), nonce: nonce(),
      })),
      success: encode({ destination: 'account', management_id: scenario === 'wrong confirmation' ? crypto.randomUUID() : managementId }),
    });
    const storage = new Map([['web-account-credential', JSON.stringify({
      token: 'account-token', issuer, rendezvous: 'wss://test.invalid/ws/id', key: peer.key,
    })]]);
    const fetch = jest.fn(async (_url: URL, options: RequestInit) => {
      const { proof } = JSON.parse(String(options.body));
      const payload = encode({
        authority: issuer, source: 'managed', management_id: managementId, user_guid: crypto.randomUUID(),
        attempt_hash: scenario === 'other attempt' ? '0'.repeat(64) : sodium.to_hex(sha256(decode(proof.attempt.payload))),
        expires_at: Math.floor(Date.now() / 1000) + clockOffset + 30, nonce: nonce(),
      });
      if (scenario === 'account changed') storage.delete('web-account-credential');
      const grant = { payload: base64(payload), signature: base64(sodium.randombytes_buf(64)) };
      return new Response(JSON.stringify({ grant: scenario === 'no grant' ? null : grant }));
    });
    const events: Record<string, string>[] = [];
    const browser = {
      localStorage: { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value) },
      crypto, fetch, navigator: { userAgent: 'Windows NT' }, location: new URL('https://page.invalid/webui/'),
      document: { addEventListener: jest.fn() }, addEventListener: jest.fn(),
      onGlobalEvent: (value: string) => events.push(JSON.parse(value)),
    } as unknown as RuntimeWindow;
    const sessionId = 'managed';
    const flush = () => new Promise<void>((resolve) => setImmediate(resolve));
    try {
      await installBridge(browser, { 'api-server': issuer, 'custom-rendezvous-server': 'wss://test.invalid', key: peer.key });
      expect(browser.setByName?.('session_add_sync', JSON.stringify({ id: peerId, sessionId, isFileTransfer: true }))).toBe('');
      browser.setByName?.('session_start', JSON.stringify({ sessionId }));
      await flush();
      expect(fetch).toHaveBeenCalledTimes(scenario.startsWith('different') ? 0 : 1);
      if (scenario === 'host denied') {
        expect(peer.stats().relayConnections).toBe(2);
        expect(login).toHaveBeenCalledTimes(2);
        const [[first], [manual]] = login.mock.calls;
        expect(first.remember_v2.length).toBeGreaterThan(0);
        expect(manual.session_id).not.toBe(first.session_id);
        expect(manual.remember_v2.length + manual.password.length).toBe(0);
        expect(events).toContainEqual(expect.objectContaining({ type: 'input-password' }));
        peer.sendFromPeer({ $case: 'login_response', value: LoginResponse.fromPartial({
          union: { $case: 'error', value: 'No Password Access' },
        }) });
        await flush();
        expect(events).toContainEqual(expect.objectContaining({ type: 'wait-remote-accept-nook' }));
        return;
      }
      expect(login).toHaveBeenCalledTimes(1);
      const request = login.mock.calls[0][0];
      expect(request.option?.supported_decoding).toBeUndefined();
      expect(request.password).toHaveLength(0);
      if (!confirmed && scenario !== 'wrong confirmation') {
        expect(events).toContainEqual(expect.objectContaining({ type: 'input-password' }));
        expect(request.remember_v2).toHaveLength(0);
        return;
      }
      const [url, options] = fetch.mock.calls[0];
      expect(url.href).toBe(issuer + '/api/policy/v2/remembered/account');
      expect(options).toMatchObject({ method: 'POST', redirect: 'error', credentials: 'omit' });
      expect(new Headers(options.headers).get('authorization')).toBe('Bearer account-token');
      const { proof, account_grant, handle } = JSON.parse(sodium.to_string(request.remember_v2));
      expect(JSON.parse(String(options.body))).toEqual({ operation: 'managed', proof });
      expect(handle).toBeNull();
      expect(account_grant.signature).toBeTruthy();
      const payload = sodium.to_string(decode(proof.attempt.payload));
      const attempt = JSON.parse(payload);
      expect(attempt).toMatchObject({
        action: 'use', destination: 'account', management_id: null, challenge: advertised, client_id: request.my_id,
        mode: 'files', session_id: String(request.session_id), scope: url64(sha256(encode(['files', '', []]))),
      });
      expect(attempt.client_public_key).not.toBe(attempt.proof_public_key);
      expect(sodium.crypto_sign_verify_detached(decode(proof.attempt.signature),
        'TcDesk/remember/v2/controller\0' + payload, decode(attempt.proof_public_key))).toBe(true);
      expect(sodium.crypto_sign_verify_detached(decode(proof.registration_signature),
        'TcDesk/remember/v2/registration\0' + payload, decode(attempt.client_public_key))).toBe(true);
      expect(request.hwid.length + request.trusted_device_v2_token.length).toBe(0);
      expect(request.trusted_device_v2_supported).toBe(false);
      expect(events.filter((event) => event.name === 'msgbox').map((event) => event.type)).toEqual(['input-2fa']);
      browser.setByName?.('send_2fa', JSON.stringify({ code: '123456', trust_this_device: true }), null, sessionId);
      await flush();
      expect(events.some((event) => event.name === 'peer_info')).toBe(confirmed);
      if (scenario === 'wrong confirmation') {
        expect(events).toContainEqual(expect.objectContaining({ type: 'error' }));
        expect(peer.stats().relayConnections).toBe(1);
      }
      expect([...storage.values()].join('')).not.toContain(managementId);
      expect(storage.get('peers') ?? '').not.toContain('password');
    } finally {
      browser.setByName?.('session_close', sessionId);
    }
  });

test('a reconnect with the same session ID keeps notes tied to the right audit row', async () => {
  await cryptoReady();
  const { installBridge } = jest.requireActual<typeof import('./bridge')>('./bridge');
  const peer = pair(peerId, 1, jest.fn(), false, undefined, { hostname: peerId }, undefined, undefined, 'fixture');
  const issuer = 'https://account.test';
  const storage = new Map([['web-account-credential', JSON.stringify({
    token: 'fixture', issuer, rendezvous: 'wss://test.invalid/ws/id', key: peer.key,
  })]]);
  const fetch = jest.fn(async (_url: URL, _options: RequestInit) => new Response('{}'));
  const events: Record<string, string>[] = [];
  const browser = {
    localStorage: { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value) },
    crypto, fetch, navigator: { userAgent: 'Windows NT' }, location: new URL('https://page.invalid/webui/'),
    document: { addEventListener: jest.fn() }, addEventListener: jest.fn(),
    onGlobalEvent: (value: string) => events.push(JSON.parse(value)),
  } as unknown as RuntimeWindow;
  const sessionId = 'audit';
  const flush = () => new Promise<void>((resolve) => setImmediate(resolve));
  const read = (name: string) => browser.getByName?.(name, '', sessionId);
  const write = (name: string, value = '') => browser.setByName?.(name, value, null, sessionId);
  let finish!: (response: Response) => void;
  try {
    await installBridge(browser, { 'api-server': issuer, 'custom-rendezvous-server': 'wss://test.invalid', key: peer.key });
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ id: peerId, sessionId, password: 'test', isFileTransfer: true }))).toBe('');
    browser.setByName?.('session_start', JSON.stringify({ sessionId }));
    await flush();
    expect(events).toContainEqual(expect.objectContaining({ name: 'peer_info' }));
    const wireId = read('conn_session_id');
    write('audit_guid', '');
    write('send_note', 'legacy');
    await flush();
    expect(fetch.mock.calls[0][1].method).toBe('POST');
    expect(JSON.parse(String(fetch.mock.calls[0][1].body))).toEqual({ id: peerId, session_id: Number(wireId), note: 'legacy' });
    write('audit_guid', 'first');
    peer.sendFromPeer({ $case: 'login_response', value: LoginResponse.fromPartial({
      union: { $case: 'peer_info', value: { hostname: peerId } },
    }) });
    await flush();
    fetch.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
    write('send_note', 'pending');
    write('reconnect');
    expect([read('audit_guid'), read('last_audit_note')]).toEqual(['first', 'legacy']);
    await flush();
    expect(read('conn_session_id')).toBe(wireId);
    expect(events.filter(e => e.name === 'peer_info').map(e => e.repeat_login)).toEqual([undefined, 'true', undefined]);
    write('audit_guid', '');
    write('send_note', 'ambiguous');
    expect(fetch).toHaveBeenCalledTimes(2);
    expect(events).toContainEqual({ name: 'toast', text: 'Could not save the session note' });
    expect([read('audit_guid'), read('last_audit_note')]).toEqual(['', '']);
    write('audit_guid', 'second');
    write('send_note', 'new');
    await flush();
    const [url, options] = fetch.mock.calls[2];
    expect([String(url), options.method, JSON.parse(String(options.body))]).toEqual([
      issuer + '/api/audit', 'PUT', { guid: 'second', note: 'new' },
    ]);
    finish(new Response('{}'));
    await flush();
    expect(read('last_audit_note')).toBe('new');
  } finally {
    finish?.(new Response('{}'));
    browser.setByName?.('session_close', sessionId);
  }
});

test('a signed Windows peer can stream on classic WebSocket and waits for all 32 writes before the EOF grant', async () => {
  await cryptoReady();
  const { installBridge } = jest.requireActual<typeof import('./bridge')>('./bridge');
  const capability = { $case: 'file_response', value: { union: { $case: 'windowed_read_supported', value: true } } } as const;
  const peer = pair(peerId, 1, () => { peer.sendFromPeer(capability); }, false, undefined, { hostname: peerId, platform: 'Windows' });
  const storage = new Map<string, string>();
  let releaseFirst!: () => void;
  let releaseLast!: () => void;
  const first = new Promise<void>((resolve) => { releaseFirst = resolve; });
  const last = new Promise<void>((resolve) => { releaseLast = resolve; });
  const written: number[] = [];
  const close = jest.fn(async () => {});
  const createWritable = async () => ({
    write: async (data: Uint8Array) => {
      written.push(data[0]);
      if (written.length === 1) await first;
      if (written.length === 32) await last;
    },
    close, abort: async () => {},
  });
  const picker = jest.fn(async () => ({ createWritable }));
  const events: Array<Record<string, unknown>> = [];
  const browser = {
    localStorage: { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value) },
    crypto: globalThis.crypto, navigator: { userAgent: 'Windows NT', userActivation: { isActive: true } },
    location: new URL('https://page.invalid/webui/'), isSecureContext: true,
    FileSystemFileHandle: { prototype: { createWritable } }, showSaveFilePicker: picker,
    document: { addEventListener: jest.fn() }, addEventListener: jest.fn(),
    onGlobalEvent: (value: string) => events.push(JSON.parse(value)),
  } as unknown as RuntimeWindow;
  Object.assign(browser, { top: browser });
  const sessionId = 'file-transfer';
  const path = 'C:\\test\\window.bin';
  const size = 32 * 128 * 1024;
  const flush = () => new Promise<void>((resolve) => setImmediate(resolve));
  const download = (id: number, listedSize: number) => browser.setByName?.('download_single_file',
    JSON.stringify({ id, path, name: 'window.bin', listed_size: String(listedSize) }), null, sessionId);
  const reply = (union: NonNullable<FileResponse['union']>) =>
    peer.sendFromPeer({ $case: 'file_response', value: { union } });
  const permission = (enabled: boolean) => peer.sendFromPeer({ $case: 'misc', value: { union: {
    $case: 'permission_info', value: { permission: PermissionInfo_Permission.File, enabled },
  } } });
  try {
    await installBridge(browser, { 'custom-rendezvous-server': 'wss://test.invalid', key: peer.key });
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ id: peerId, sessionId, password: 'test', isFileTransfer: true }))).toBe('');
    browser.setByName?.('session_start', JSON.stringify({ sessionId }));
    await flush();
    expect(events).toContainEqual(expect.objectContaining({ name: 'peer_info', platform: 'Windows' }));
    expect(download(1, 128 * 1024 * 1024 + 1)).toBe(true);
    expect(picker).not.toHaveBeenCalled();
    expect(peer.fileActions).toHaveLength(0);

    permission(false);
    peer.sendFromPeer(capability);
    await flush();
    expect(download(2, size)).toBe(false);
    permission(true);
    await flush();
    expect(download(2, size)).toBe(true);
    expect(picker).toHaveBeenCalledWith({ suggestedName: 'window.bin' });
    await flush();
    const open = { $case: 'open_windowed_read', value: { id: 2, path, include_hidden: false, file_num: 0, file_type: 0 } };
    expect(peer.fileActions).toEqual([open]);
    reply({ $case: 'dir', value: { id: 2, path, entries: [{
      entry_type: FileType.File, name: '', size: BigInt(size), modified_time: 0n, is_hidden: false,
    }] } });
    await flush();
    const grant = (written_blocks: bigint) => ({ $case: 'next_read_window', value: { id: 2, written_blocks } });
    expect(peer.fileActions).toEqual([open, grant(0n)]);
    for (let i = 0; i < 32; i++) {
      reply({ $case: 'block', value: { id: 2, file_num: 0, blk_id: 0, compressed: false, data: new Uint8Array(128 * 1024).fill(i) } });
    }
    await flush();
    expect(written).toEqual([0]);
    expect(peer.fileActions).toEqual([open, grant(0n)]);
    releaseFirst();
    await flush();
    expect(written).toEqual(Array.from({ length: 32 }, (_, i) => i));
    expect(peer.fileActions).toEqual([open, grant(0n)]);
    releaseLast();
    await flush();
    expect(peer.fileActions).toEqual([open, grant(0n), grant(32n)]);
    expect(close).not.toHaveBeenCalled();
    reply({ $case: 'block', value: { id: 2, file_num: 0, blk_id: 0, compressed: false, data: new Uint8Array() } });
    reply({ $case: 'done', value: { id: 2, file_num: 1 } });
    await flush();
    expect(close).toHaveBeenCalledTimes(1);
    expect(events).toContainEqual({ name: 'job_done', id: '2', file_num: '1' });
  } finally {
    releaseFirst();
    releaseLast();
    browser.setByName?.('session_close', sessionId);
  }
});

function session(key: string, event: (name: string, content?: Record<string, unknown>) => void,
  loginMethod = '', map = new Map<string, string>(), mode = ConnType.DEFAULT_CONN, password = 'wrong',
  addressBookOwner?: () => string, trustCurrent?: () => boolean) {
  const storage = {
    getItem: (key: string) => map.get(key) ?? null,
    setItem: (key: string, value: string) => map.set(key, value),
  } as unknown as Storage;
  return new BrowserSession({
    id: peerId, sessionId: 'ui-session', password, sharedPassword: false, mode, loginMethod,
  }, { rendezvous: 'wss://test.invalid', relay: '', key, websocketPort: '' },
  new BrowserSettings(storage, globalThis.crypto), { event, media: jest.fn(), clear: jest.fn(), inputAllowed: jest.fn(), displayLayout: jest.fn(), addressBookOwner,
    trustedDevice: trustCurrent && { current: trustCurrent, origin: 'https://page.invalid', owner: '' } },
  'Linux', SupportedDecoding.fromPartial({ ability_vp9: 1 }), { audio: false, clipboard: mode === ConnType.DEFAULT_CONN });
}

test('the signed Web session offers saved chroma and samples peer payloads and delivered frames while the overlay is hidden', async () => {
  await cryptoReady();
  const { installBridge } = jest.requireActual<typeof import('./bridge')>('./bridge');
  const login = jest.fn<void, [LoginRequest]>();
  const display = DisplayInfo.fromPartial({ width: 64, height: 48 });
  const peer = pair(peerId, 1, login, false, undefined, {
    hostname: peerId, platform: 'Linux', version: '1.4.7', displays: [display, display],
    encoding: SupportedEncoding.fromPartial({ vp8: true }),
  });
  const storage = new Map([['user-default-options', JSON.stringify({ i444: 'Y' })]]);
  const events: Array<Record<string, unknown>> = [];
  let ready: (() => void) | undefined;
  const render = jest.fn();
  const browser = {
    localStorage: { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value) },
    crypto: globalThis.crypto, navigator: { userAgent: 'Windows NT' }, location: new URL('https://page.invalid/webui/'),
    document: { addEventListener: jest.fn() }, addEventListener: jest.fn(), onVideoFrame: render,
    onGlobalEvent: (value: string) => {
      const event = JSON.parse(value);
      events.push(event);
      if (event.name === 'peer_info') ready?.();
    },
  } as unknown as RuntimeWindow;
  class Decoder {
    static async isConfigSupported() { return { supported: true }; }
    state = 'unconfigured';
    decodeQueueSize = 0;
    constructor(private callbacks: VideoDecoderInit) {}
    configure() { this.state = 'configured'; }
    decode() {
      this.callbacks.output({ codedWidth: 64, codedHeight: 48, displayWidth: 64, displayHeight: 48, format: 'I420', close: jest.fn() } as unknown as VideoFrame);
    }
    async flush() {}
    close() { this.state = 'closed'; }
  }
  const decoder = globalThis.VideoDecoder;
  const chunk = globalThis.EncodedVideoChunk;
  globalThis.VideoDecoder = Decoder as unknown as typeof VideoDecoder;
  globalThis.EncodedVideoChunk = class {} as unknown as typeof EncodedVideoChunk;
  jest.useFakeTimers({ doNotFake: ['queueMicrotask'] });
  let now = 100;
  const clock = jest.spyOn(performance, 'now').mockImplementation(() => now);
  async function open(sessionId: string) {
    const connected = new Promise<void>((resolve) => { ready = resolve; });
    expect(browser.setByName?.('session_add_sync', JSON.stringify({ id: peerId, sessionId, password: 'test' }))).toBe('');
    browser.setByName?.('session_start', JSON.stringify({ sessionId }));
    await connected;
  }
  const samples = () => events.filter((event) => event.name === 'update_quality_status');
  const menu = () => JSON.parse(browser.getByName?.('alternative_codecs') ?? '{}');
  try {
    await installBridge(browser, { 'custom-rendezvous-server': 'wss://test.invalid', key: peer.key });
    await open('initial');
    expect(login.mock.calls[0][0].option?.supported_decoding?.prefer_chroma).toBe(Chroma.I444);
    expect(menu()).toEqual({ vp8: true, vp9: true, av1: false, h264: false, h265: false });
    expect(browser.getByName?.('option:toggle', 'show-quality-monitor', 'initial')).toBe('false');
    browser.setByName?.('option:toggle', 'i444', null, 'initial');
    expect(peer.decodingUpdates).toHaveLength(0);
    browser.setByName?.('change_prefer_codec', '', null, 'initial');
    expect(peer.decodingUpdates.map((offer) => offer.prefer_chroma)).toEqual([Chroma.I420]);
    browser.setByName?.('switch_display', JSON.stringify({ value: [0, 1] }), null, 'initial');

    const bytes = peer.sendFromPeer({ $case: 'misc', value: { union: {
      $case: 'supported_encoding', value: SupportedEncoding.fromPartial({ av1: true }),
    } } }) + peer.sendFromPeer({ $case: 'video_frame', value: WireVideoFrame.fromPartial({
      display: 0, union: { $case: 'vp9s', value: { frames: Array.from({ length: 5 }, (_, index) => ({
        key: index === 0, data: new Uint8Array(100),
      })) } },
    }) }) + peer.sendFromPeer({ $case: 'audio_frame', value: { data: new Uint8Array(1024) } }) +
      peer.sendFromPeer({ $case: 'test_delay', value: { time: 0n, from_client: false, last_delay: 26, target_bitrate: 1200, hw_encode: 0 } });
    now += 2500;
    await jest.advanceTimersByTimeAsync(1000);
    expect(render).toHaveBeenCalledTimes(5);
    expect(menu()).toEqual({ vp8: false, vp9: true, av1: true, h264: false, h265: false });
    expect(samples()).toEqual([
      { name: 'update_quality_status', delay: '26', target_bitrate: '1200' },
      { name: 'update_quality_status', speed: `${(bytes / 1024 / 2.5).toFixed(2)}kB/s`, fps: '{"0":2,"1":0}', codec_format: 'VP9', chroma: '4:2:0' },
    ]);

    browser.setByName?.('option:toggle', 'show-quality-monitor', null, 'initial');
    expect(browser.getByName?.('option:toggle', 'show-quality-monitor', 'initial')).toBe('true');
    expect(peer.decodingUpdates).toHaveLength(1);
    now += 1000;
    await jest.advanceTimersByTimeAsync(1000);
    expect(samples().at(-1)).toMatchObject({ speed: '0.00kB/s', fps: '{"0":0,"1":0}' });

    await open('replacement');
    expect(login.mock.calls[1][0].option?.supported_decoding?.prefer_chroma).toBe(Chroma.I420);
    expect(JSON.parse(storage.get('peers') ?? '{}')[peerId].i444).toBe('');
    now += 1000;
    await jest.advanceTimersByTimeAsync(1000);
    expect(samples()).toHaveLength(4);
    expect(samples().at(-1)).toMatchObject({ speed: '0.00kB/s', fps: '{"0":0}', codec_format: '-', chroma: '-' });
    browser.setByName?.('session_close', 'replacement');
    now += 1000;
    await jest.advanceTimersByTimeAsync(1000);
    expect(samples()).toHaveLength(4);
  } finally {
    browser.setByName?.('session_close', 'initial');
    browser.setByName?.('session_close', 'replacement');
    clock.mockRestore();
    jest.useRealTimers();
    globalThis.VideoDecoder = decoder;
    globalThis.EncodedVideoChunk = chunk;
  }
});

test.each([[0, false], [1, true]] as const)('key exchange v%i with View Mode=%s completes password and 2FA retry', async (version, viewOnly) => {
  await cryptoReady();
  const loginAttempts = jest.fn<void, [LoginRequest]>();
  const { key, stats } = pair(peerId, version, loginAttempts);
  const events: string[] = [];
  const storage = new Map([['peers', JSON.stringify({ [peerId]: { 'view-only': viewOnly ? 'Y' : '' } })]]);
  let controller: BrowserSession | undefined;
  try {
    await new Promise<void>((resolve, reject) => {
      controller = session(key, (event, content) => {
        events.push(event);
        if (event === 'msgbox' && content?.type === 're-input-password') {
          controller?.login({ password: 'correct', osUsername: '', osPassword: '', remember: true });
        } else if (event === 'msgbox' && content?.type === 'input-2fa') {
          controller?.send2FA('123456');
        } else if (event === 'msgbox') {
          reject(new Error(String(content?.text)));
        } else if (event === 'peer_info') {
          resolve();
        }
      }, '', storage, ConnType.DEFAULT_CONN, 'wrong', () => 'current-account');
      controller.start();
    });
    expect(stats()).toEqual({ relayConnections: 1, clientKeyVersion: version, clientCode: '123456' });
    expect(loginAttempts).toHaveBeenCalledTimes(2);
    const expectedClipboard = viewOnly ? OptionMessage_BoolOption.Yes : OptionMessage_BoolOption.No;
    expect(loginAttempts.mock.calls.map(([login]) => login.option?.disable_clipboard)).toEqual([expectedClipboard, expectedClipboard]);
    expect(events[0]).toBe('connection_ready');
    expect(controller?.hasPermission('keyboard')).toBe(true);
    expect(JSON.parse(storage.get('peers') ?? '{}')[peerId]).toMatchObject({
      addressBookOwner: 'current-account', addressBookPasswordOwner: 'current-account',
    });
  } finally {
    controller?.close();
  }
});

test.each([
  { supported: true, check: true, size: 32 },
  { supported: true, check: false, size: 32 },
  { supported: false, check: true, size: 32 },
  { supported: true, check: true, size: 31 },
  { supported: true, check: true, size: 0 },
  { supported: true, check: true, size: 32, mode: ConnType.TERMINAL },
  { supported: true, check: true, size: 32, forget: true },
])('signed trusted-device challenge %j', async ({ supported, check, size, mode, forget }) => {
  await cryptoReady();
  const issued = new Uint8Array(size).fill(47);
  const saved: Uint8Array[] = [];
  let forgotten = false;
  mockBrowserGrant.mockResolvedValueOnce({
    withCredential: async (_, current, send) => { if (current()) send(!forgotten); },
    save: async (token) => { saved.push(token.slice()); return true; },
  });
  const codes: boolean[] = [];
  const { key } = pair(peerId, 1, (login) => {
    expect(login.trusted_device_v2_supported).toBe(true);
    expect(login.hwid).toHaveLength(0);
  }, false, undefined, undefined, { supported, issued, onCode: (_, trust) => codes.push(trust) });
  let prompts = 0;
  let warnings = 0;
  let controller: BrowserSession;
  const completed = new Promise<void>((resolve, reject) => {
    controller = session(key, (name, content) => {
      if (name === 'msgbox' && content?.type === 'input-2fa') {
        expect(controller.canTrustBrowser).toBe(supported);
        expect(controller.canReconnectWithCode).toBe(supported);
        if (prompts++ === 0) controller.send2FA('000000', true);
        else {
          forgotten = forget === true;
          controller.send2FA('123456', check);
        }
      } else if (name === 'msgbox') reject(new Error(String(content?.text)));
      else if (name === 'toast') warnings++;
      else if (name === 'peer_info') setImmediate(resolve);
    }, '', undefined, mode ?? ConnType.DEFAULT_CONN, 'correct', undefined, () => true);
    controller.start();
  });
  try {
    await completed;
    expect(codes).toEqual([supported, supported && check && !forget]);
    const eligible = size === 32 && mode !== ConnType.TERMINAL && !forget;
    expect(saved).toEqual(supported && check && eligible ? [issued] : []);
    expect(warnings).toBe(Number(supported && check && !eligible));
  } finally {
    controller!.close();
  }
});

test('a changed account and a fresh code-only connection do not present a saved credential', async () => {
  await cryptoReady();
  const token = new Uint8Array(32).fill(73);
  let currentAccount = true;
  const grant: BrowserGrant = {
    withCredential: async (_, current, send) => { if (current()) send(true, token); },
    save: jest.fn(),
  };
  mockBrowserGrant.mockResolvedValueOnce(grant);
  const logins: LoginRequest[] = [];
  const enrollments: boolean[] = [];
  const { key } = pair(peerId, 1, login => logins.push(login), false, undefined, undefined, {
    supported: true, issued: token, onCode: (_, trust) => enrollments.push(trust),
  });
  let controller: BrowserSession;
  try {
    await new Promise<void>((resolve, reject) => {
      controller = session(key, (name, content) => {
        if (name === 'msgbox' && content?.type === 'input-2fa') {
          if (logins.length === 1) {
            currentAccount = false;
            expect(controller.canTrustBrowser).toBe(false);
            controller.reconnectWithCode(controller.verificationPrompt);
          } else {
            expect(controller.canTrustBrowser).toBe(false);
            controller.send2FA('123456', true);
          }
        } else if (name === 'msgbox') reject(new Error(String(content?.text)));
        else if (name === 'peer_info') resolve();
      }, '', undefined, ConnType.DEFAULT_CONN, 'correct', undefined, () => currentAccount);
      controller.start();
    });
    expect(logins.map(login => login.trusted_device_v2_supported)).toEqual([true, false]);
    expect(logins[0].session_id).not.toBe(logins[1].session_id);
    expect(logins[0].trusted_device_v2_token).toEqual(token);
    expect(logins[1].trusted_device_v2_token).toHaveLength(0);
    expect(enrollments).toEqual([false]);
    expect(grant.save).not.toHaveBeenCalled();
  } finally {
    controller!.close();
  }
});

test('a signed identity for a different peer never opens the relay or sends credentials', async () => {
  await cryptoReady();
  const login = jest.fn();
  const { key, stats } = pair('another-host', 1, login);
  let controller: BrowserSession | undefined;
  try {
    const error = await new Promise<unknown>((resolve, reject) => {
      controller = session(key, (event, content) => {
        if (event === 'msgbox') resolve(content?.text);
        else if (event === 'connection_ready') reject(new Error('Unverified peer was marked secure'));
      });
      controller.start();
    });
    expect(error).toContain('does not match');
    expect(stats().relayConnections).toBe(0);
    expect(login).not.toHaveBeenCalled();
  } finally {
    controller?.close();
  }
});

test('approval preserves local peer settings without exporting the prior account alias and hash', async () => {
  await cryptoReady();
  const login = jest.fn();
  const { key, stats } = pair(peerId, 1, login, true);
  const saved = {
    alias: 'Prior account alias', password: `${'A'.repeat(43)}=`, password_salt: salt,
    addressBookAliasOwner: 'previous', addressBookPasswordOwner: 'previous',
  };
  const storage = new Map([['peers', JSON.stringify({ [peerId]: saved })]]);
  let controller: BrowserSession | undefined;
  try {
    const response = await new Promise<Record<string, unknown> | undefined>((resolve) => {
      controller = session(key, (event, content) => {
        if (event === 'msgbox' && content?.title === 'Connection closed') resolve(content);
      }, 'request-approval', storage, ConnType.DEFAULT_CONN, '', () => 'current');
      controller.start();
    });
    expect(login).toHaveBeenCalledTimes(1);
    expect(login.mock.calls[0][0].password).toHaveLength(0);
    const settings = new BrowserSettings({ getItem: (key: string) => storage.get(key) ?? null } as Storage, globalThis.crypto);
    expect(settings.getPeer(peerId)).toMatchObject(saved);
    expect(settings.recentPeersForAddressBook('current', [peerId])).toEqual([
      { id: peerId, username: 'Tester', hostname: peerId, platform: '', alias: '' },
    ]);
    expect(settings.recentPeers()[0].alias).toBe(saved.alias);
    expect(response?.hasRetry).toBe(false);
    expect(stats().relayConnections).toBe(1);
  } finally {
    controller?.close();
  }
});

test.each([['terminal-admin', 'terminal-admin-login'], ['terminal-admin-request-approval', 'terminal-admin-login-request-approval']])(
  '%s waits for OS credentials, sends the separate terminal service ID and preserves the remembered peer hash', async (method, prompt) => {
    await cryptoReady();
    const login = jest.fn<void, [LoginRequest]>();
    const { key } = pair(peerId, 1, login, false, undefined, { platform: 'Windows', features: { terminal: true, privacy_mode: false, port_forward_mux: false, port_forward_multi_target: false, port_forward_udp: false, usb_tunnel: 0 } });
    const password = saltedPassword('correct', salt);
    const saved = { password: sodium.to_base64(password, sodium.base64_variants.ORIGINAL), password_salt: salt,
      'terminal-service-id': 'regular', 'terminal-admin-service-id': 'admin' };
    const storage = new Map([['peers', JSON.stringify({ [peerId]: saved })]]);
    let controller: BrowserSession | undefined;
    try {
      await new Promise<void>((resolve, reject) => {
        controller = session(key, (event, content) => {
          if (event === 'msgbox' && content?.type === prompt) {
            expect(login).not.toHaveBeenCalled();
            controller?.login({ password: '', osUsername: '', osPassword: 'ignored', remember: false });
            controller?.login({ password: '', osUsername: ' Administrator ', osPassword: 'example', remember: false });
          } else if (event === 'msgbox') {
            reject(new Error(String(content?.text)));
          } else if (event === 'peer_info') resolve();
        }, method, storage, ConnType.TERMINAL, '');
        controller.start();
      });
      expect(login.mock.calls).toHaveLength(1);
      expect(login.mock.calls[0][0].option?.supported_decoding).toBeUndefined();
      expect(login.mock.calls[0][0]).toMatchObject({
        union: { $case: 'terminal', value: { service_id: 'admin' } },
        os_login: { username: 'Administrator', password: 'example' },
        password: method.endsWith('request-approval') ? new Uint8Array() : challengePassword(password, challenge),
      });
      expect(JSON.parse(storage.get('peers') ?? '{}')[peerId]).toMatchObject(saved);
      expect([...storage.values()].join('')).not.toContain('example');
    } finally {
      controller?.close();
    }
  });

test('an administrator login refused by the peer is shown as plain text and never opens the terminal', async () => {
  await cryptoReady();
  const reason = 'Please visit https://peer.invalid/refusal';
  const { key } = pair(peerId, 1, jest.fn(), false, undefined, reason);
  let controller: BrowserSession | undefined;
  try {
    const error = await new Promise<Record<string, unknown> | undefined>((resolve, reject) => {
      controller = session(key, (event, content) => {
        if (event === 'peer_info') reject(new Error('The declined terminal opened'));
        if (event !== 'msgbox') return;
        if (content?.type === 'terminal-admin-login') {
          controller?.login({ password: '', osUsername: 'Administrator', osPassword: 'example', remember: false });
        } else resolve(content);
      }, 'terminal-admin', new Map(), ConnType.TERMINAL);
      controller.start();
    });
    expect(error).toMatchObject({ title: 'Login Error', text: reason, link: '', allowLinks: false });
  } finally {
    controller?.close();
  }
});

test('using an advertised cross-host relay requires an explicit setting', () => {
  const options = { rendezvous: 'rendezvous.test', relay: '', key: '', websocketPort: '' };
  const rendezvous = new URL('wss://rendezvous.test:8443/ws/id');
  expect(relayEndpoint(options, rendezvous, 'rendezvous.test:21117').href).toBe('wss://rendezvous.test:8443/ws/relay');
  expect(() => relayEndpoint(options, rendezvous, 'relay.test:21117')).toThrow('Relay Server settings');
  expect(relayEndpoint({ ...options, relay: 'https://relay.test/tenant/relay' }, rendezvous, 'relay.test:21117').href)
    .toBe('wss://relay.test/tenant/relay');
});

test('saved custom image quality and FPS are sent on login and reconnect', async () => {
  await cryptoReady();
  const login = jest.fn<void, [LoginRequest]>();
  const { key, stats } = pair(peerId, 1, login);
  const storage = new Map([['peers', JSON.stringify({ [peerId]: {
    image_quality: 'custom', custom_image_quality: '73', 'custom-fps': '54', 'lock-after-session-end': 'Y',
  } })]]);
  let controller: BrowserSession | undefined;
  let authenticated = 0;
  try {
    await new Promise<void>((resolve, reject) => {
      controller = session(key, (event, content) => {
        if (event === 'msgbox' && content?.type === 're-input-password') {
          controller?.login({ password: 'correct', osUsername: '', osPassword: '', remember: true });
        } else if (event === 'msgbox' && content?.type === 'input-2fa') {
          controller?.send2FA('123456');
        } else if (event === 'msgbox') {
          reject(new Error(String(content?.text)));
        } else if (event === 'peer_info') {
          if (++authenticated === 1) controller?.reconnect();
          else resolve();
        }
      }, '', storage);
      controller.start();
    });
    expect(stats().relayConnections).toBe(2);
    expect(login.mock.calls).toHaveLength(3);
    for (const [request] of login.mock.calls) {
      expect(request.option).toMatchObject({ image_quality: ImageQuality.NotSet, custom_image_quality: 73 << 8, custom_fps: 54,
        lock_after_session_end: OptionMessage_BoolOption.Yes });
    }
  } finally {
    controller?.close();
  }
});

test('hardware KVM login requires a versioned peer acknowledgment and rejects legacy camera-only acknowledgment', async () => {
  await cryptoReady();
  const active = KvmStatus.fromPartial({
    version: 1, target: 'console', capture: KvmStatus_Capture.Streaming, input: KvmStatus_Input.Controlling,
  });
  const acceptedLogin = jest.fn<void, [LoginRequest]>();
  const acceptedPeer = pair(peerId, 1, acceptedLogin, false, active);
  let accepted: BrowserSession | undefined;
  try {
    await new Promise<void>((resolve, reject) => {
      accepted = session(acceptedPeer.key, (event, content) => {
        if (event === 'msgbox') reject(new Error(String(content?.text)));
        else if (event === 'hardware_kvm_status' && content?.capture === KvmStatus_Capture.Streaming) {
          expect(content).toMatchObject({ round: '1', width: 1280, height: 720, target: 'console' });
          resolve();
        }
      }, 'hardware-kvm-control', new Map(), ConnType.VIEW_CAMERA);
      accepted.start();
    });
    const login = acceptedLogin.mock.calls[0][0];
    expect(login.union).toMatchObject({ $case: 'view_camera', value: { hardware_kvm: { version: 1, request_input: true } } });
    const key = { hardware_kvm: 'key', usage: '458756', down: '1', round: '1' };
    accepted?.hardwareKvmInput(key, true);
    accepted?.hardwareKvmFrameDecoded();
    accepted?.hardwareKvmInput(key, true);
    expect(acceptedPeer.hardwareInputs()).toEqual([]);
    accepted?.hardwareKvmInput({ hardware_kvm: 'frame_ready', round: '1', receipt: '1' }, false);
    accepted?.hardwareKvmInput(key, true);
    expect(acceptedPeer.hardwareInputs()).toEqual([{ union: { $case: 'key', value: { usage: 0x70004, down: true } } }]);
    accepted?.releaseHardwareKvm();
    accepted?.hardwareKvmInput(key, false);
    expect(acceptedPeer.hardwareInputs().slice(1)).toEqual([{ union: { $case: 'release_all', value: true } }]);
    accepted?.send({ $case: 'key_event', value: KeyEvent.fromPartial({ down: true }) });
    expect(acceptedPeer.ordinaryInputs()).toBe(0);
  } finally {
    accepted?.close();
  }
  expect(acceptedPeer.hardwareInputs().at(-1)).toEqual({ union: { $case: 'release_all', value: true } });

  const legacyLogin = jest.fn<void, [LoginRequest]>();
  const legacyPeer = pair(peerId, 1, legacyLogin, false, null);
  let legacy: BrowserSession | undefined;
  try {
    const error = await new Promise<Record<string, unknown> | undefined>((resolve) => {
      legacy = session(legacyPeer.key, (event, content) => {
        if (event === 'msgbox') resolve(content);
      }, 'hardware-kvm-control', new Map(), ConnType.VIEW_CAMERA);
      legacy.start();
    });
    expect(legacyLogin.mock.calls[0][0].union).toMatchObject({
      $case: 'view_camera', value: { hardware_kvm: { version: 1, request_input: true } },
    });
    expect(error).toMatchObject({ title: 'Connection closed', hasRetry: false });
    expect(legacyPeer.hardwareInputs()).toEqual([]);
  } finally {
    legacy?.close();
  }
});
