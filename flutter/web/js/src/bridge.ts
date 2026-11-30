import { stringifyBigInt, stringResult, translate, versionNumber } from './common';
import { BrowserSession } from './connection';
import { cryptoReady } from './crypto';
import { rendezvousEndpoint } from './endpoints';
import { appName, buildDate, version } from './generated/metadata';
import { CaptureDisplays, ImageQuality, Misc, OptionMessage, OptionMessage_BoolOption, SwitchDisplay } from './generated/message';
import { ConnType, OnlineRequest, RendezvousMessage } from './generated/rendezvous';
import { languages } from './generated/translations';
import { BrowserInput } from './input';
import { browserPlatform, BrowserSettings, parseObject, serverAddress, serverOptions, text, webDeviceName } from './settings';
import { BinarySocket } from './transport';
import { BrowserVideo, maxDisplayDecoders, probeDecoders, sessionDecoding } from './video';

type CursorCallback = (hotx: number, hoty: number, width: number, height: number, pixels: Uint8Array | null) => void;

export interface RuntimeWindow extends Window {
  isMobile?: () => boolean;
  init?: () => Promise<void>;
  getByName?: (name: string, arg?: string) => string;
  setByName?: (name: string, value?: unknown, extra?: unknown, sessionId?: string) => unknown;
  reloadShortcuts?: (config: string) => void;
  getCursorShape?: (id: string, callback: CursorCallback) => void;
  onInitFinished?: () => void;
  dialog?: (type: string, title: string, message: string) => void;
  onRegisteredEvent?: (message: string) => void;
  onGlobalEvent?: (message: string) => void;
  onLoadAbFinished?: (data: string) => void;
  onLoadGroupFinished?: (data: string) => void;
  onFullscreenChanged?: (enabled: boolean) => void;
  onVideoFrame?: ((display: number, frame: VideoFrame) => void) | null;
  onRgba?: (display: number, pixels: Uint8Array) => void;
}

export function installBridge(browser: RuntimeWindow): Promise<void> {
  const settings = new BrowserSettings(browser.localStorage, browser.crypto);
  const localPlatform = browserPlatform(browser.navigator.userAgent);
  let availableDecoders: Awaited<ReturnType<typeof probeDecoders>> = new Set();
  const runtimeReady = Promise.all([cryptoReady, probeDecoders()]).then(([, decoders]) => {
    settings.identity();
    availableDecoders = decoders;
  });
  let initialized = false;
  let accountAuthError = '';
  let active: { session: BrowserSession; input: BrowserInput; video: BrowserVideo } | undefined;
  let rejectedSession: { id: string; error: string } | undefined;
  let presenceQuery: AbortController | undefined;

  function networkOptions() {
    return {
      rendezvous: settings.get('custom-rendezvous-server'), relay: settings.get('relay-server'),
      key: settings.get('key'), websocketPort: settings.get('websocket-port'),
    };
  }

  async function queryPresence(json: string) {
    presenceQuery?.abort();
    const peers: unknown = JSON.parse(json);
    if (!Array.isArray(peers) || peers.length === 0 || !peers.every((id) => typeof id === 'string')) return;
    const query = new AbortController();
    presenceQuery = query;
    let socket: BinarySocket | undefined;
    try {
      socket = new BinarySocket(rendezvousEndpoint(networkOptions()), query.signal);
      await socket.ready;
      socket.send(RendezvousMessage.encode({
        union: { $case: 'online_request', value: OnlineRequest.fromPartial({ id: 'web', peers }) },
      }).finish());
      let result = RendezvousMessage.decode(await socket.read(4000)).union;
      if (result?.$case === 'key_exchange') result = RendezvousMessage.decode(await socket.read(4000)).union;
      query.signal.throwIfAborted();
      if (result?.$case !== 'online_response' || result.value.states.length < Math.ceil(peers.length / 8)) return;
      const states = result.value.states;
      const onlines: string[] = [];
      const offlines: string[] = [];
      peers.forEach((id, index) => {
        const online = (states[index >> 3] & (128 >> (index & 7))) !== 0;
        (online ? onlines : offlines).push(id);
      });
      browser.onRegisteredEvent?.(JSON.stringify({ name: 'callback_query_onlines', onlines: onlines.join(','), offlines: offlines.join(',') }));
    } catch (error) {
      if (!query.signal.aborted) console.debug('Could not query peer availability', error);
    } finally {
      socket?.close();
      if (presenceQuery === query) presenceQuery = undefined;
    }
  }

  function event(name: string, content: Record<string, unknown> = {}) {
    const fields = Object.fromEntries(Object.entries(content).map(([key, value]) => [key, stringResult(value)]));
    browser.onGlobalEvent?.(JSON.stringify({ ...fields, name }));
  }

  function closeSession() {
    rejectedSession = undefined;
    if (!active) return;
    active.input.close();
    active.session.close();
    active = undefined;
  }

  function createSession(payload: Record<string, unknown>): string {
    const id = text(payload.id).trim().replace(/\s+/g, '').replace(/[\\/]r$/, '');
    if (!id) return 'Enter the remote computer’s ID';
    if (payload.isFileTransfer === true) return 'File transfer is unavailable in this build';
    if (payload.isTerminal === true) return 'Remote terminal is unavailable in this build';
    if (!availableDecoders.size) return 'This browser cannot decode remote video';
    if (!text(payload.sessionId)) return 'The remote session has no ID';
    const mode = payload.isViewCamera === true ? ConnType.VIEW_CAMERA : ConnType.DEFAULT_CONN;
    const video = new BrowserVideo(browser, availableDecoders,
      (display) => session.send({ $case: 'misc', value: { union: { $case: 'refresh_video_display', value: display } } }),
      (message) => event('msgbox', { type: 'error', title: 'Remote video', text: message, link: '' }),
    );
    const input = new BrowserInput(browser, (message) => session.send(message));
    const session = new BrowserSession({
      id, sessionId: text(payload.sessionId), password: text(payload.password), mode,
      sharedPassword: payload.is_shared_password === true, loginMethod: text(payload.login_method),
    }, networkOptions(), settings, {
      event,
      clear: () => { input.allow(false); video.close(); },
      displayLayout: (layout, initial) => video.setDisplayLayout(layout, initial),
      inputAllowed: (allowed) => input.allow(allowed && mode === ConnType.DEFAULT_CONN && session.getOption('view-only') !== 'Y'),
      media: (message) => {
        if (message.union?.$case === 'video_frame') video.push(message.union.value);
        else if (message.union?.$case === 'cursor_id') event('cursor_id', { id: message.union.value });
        else if (message.union?.$case === 'cursor_position') event('cursor_position', { ...message.union.value });
      },
    }, localPlatform, sessionDecoding(availableDecoders));
    active = { session, input, video };
    return '';
  }

  function sendMisc(command: NonNullable<Misc['union']>) {
    active?.session.send({ $case: 'misc', value: { union: command } });
  }

  function unavailable(name: string) {
    const message = `This version of ${appName} Web doesn't support ${name.replaceAll('_', ' ')}.`;
    browser.dialog?.('error', 'Unsupported action', message);
    return message;
  }

  function peerEvent(name: string, peers: ReturnType<BrowserSettings['recentPeers']>) {
    browser.onRegisteredEvent?.(JSON.stringify({ name, peers: JSON.stringify(peers) }));
  }

  function read(name: string, arg: string): unknown {
    switch (name) {
      case 'app-name': return appName;
      case 'version': return version;
      case 'build_date': return buildDate;
      case 'get_version_number': return versionNumber(arg);
      case 'my_id': return 'web';
      case 'my_name': return webDeviceName();
      case 'local_os': return localPlatform;
      case 'uuid': return settings.identity();
      case 'option': return settings.get(arg);
      case 'options': return Object.fromEntries(serverOptions.map((key) => [key, settings.get(key)]).filter(([, value]) => value));
      case 'option:local':
      case 'option:flutter:local':
      case 'option:flutter:peer':
      case 'envvar': return settings.get(`${name}:${arg}`);
      case 'option:user:default': return settings.userDefault(arg);
      case 'option:session': return active?.session.getOption(arg) ?? settings.userDefault(arg);
      case 'image_quality': return active?.session.getOption('image_quality') ?? settings.userDefault('image_quality');
      case 'option:peer': {
        const payload = parseObject(arg);
        const key = text(payload.name);
        return text(settings.getPeer(text(payload.id))?.[key], settings.userDefault(key));
      }
      case 'option:toggle': return active?.session.getOption(arg) === 'Y';
      case 'remember': return active?.session.persistentPassword ?? false;
      case 'translate': {
        const payload = parseObject(arg);
        return translate(text(payload.locale), text(payload.text), settings.get('option:local:lang'));
      }
      case 'langs': return languages;
      case 'get_conn_status': return { status_num: active?.session.status ?? 0 };
      case 'api_server': return settings.apiServer(browser.location, arg);
      case 'test_if_valid_server':
        try {
          serverAddress(arg);
          return '';
        } catch {
          return 'Invalid server address';
        }
      case 'is_using_public_server': return !settings.get('custom-rendezvous-server');
      case 'fav': return settings.favorites();
      case 'peer_exists': return settings.getPeer(arg) !== undefined;
      case 'peer_has_password': return !!settings.getPeer(arg)?.password;
      case 'load_recent_peers':
        peerEvent(name, settings.recentPeers());
        return '';
      case 'load_recent_peers_sync': return { peers: JSON.stringify(settings.recentPeers()) };
      case 'load_fav_peers': {
        const favorites = settings.favorites();
        peerEvent(name, settings.recentPeers().filter((peer) => favorites.includes(peer.id)));
        return '';
      }
      case 'fullscreen': return browser.document.fullscreenElement ? 'Y' : 'N';
      case 'main_display': return { w: browser.screen.availWidth, h: browser.screen.availHeight, scaleFactor: browser.devicePixelRatio };
      case 'enable_trusted_devices': return 'N';
      case 'alternative_codecs': return Object.fromEntries((['vp8s', 'vp9s', 'av1s', 'h264s', 'h265s'] as const).map((codec) => [codec.slice(0, -1), availableDecoders.has(codec)]));
      case 'account_auth_result': return accountAuthError ? { state_msg: '', failed_msg: accountAuthError } : '';
      case 'resolve_avatar_url': {
        if (!arg) return '';
        const apiServer = settings.apiServer(browser.location);
        if (!apiServer) return '';
        const url = new URL(arg, `${apiServer}/`);
        return ['http:', 'https:'].includes(url.protocol) ? url.href : '';
      }
      case 'audit_server':
      case 'audit_guid':
      case 'last_audit_note': return '';
      case 'conn_session_id': return active?.session.sessionId;
      case 'login_method': return active?.session.request.loginMethod;
      case 'platform': return active?.session.platform;
      default: throw new Error(`Unknown browser query: ${name}`);
    }
  }

  async function fullscreen(value: string): Promise<void> {
    try {
      if (value === 'Y' && !browser.document.fullscreenElement) {
        await browser.document.documentElement.requestFullscreen();
      } else if (value !== 'Y' && browser.document.fullscreenElement) {
        await browser.document.exitFullscreen();
      }
    } catch (error) {
      browser.dialog?.('error', 'Fullscreen', String(error));
    }
  }

  function write(name: string, raw: unknown, extra: unknown, sessionId: string): unknown {
    if (sessionId) {
      if (sessionId === active?.session.request.sessionId) return writeSession(name, raw, extra);
      return;
    }
    const value = text(raw);
    switch (name) {
      case 'option':
      case 'option:local':
      case 'option:flutter:local':
      case 'option:flutter:peer':
      case 'envvar': {
        const payload = parseObject(value);
        const key = text(payload.name);
        if (!key) throw new Error('Missing option name');
        settings.set(name === 'option' ? key : `${name}:${key}`, text(payload.value));
        return;
      }
      case 'options': {
        const options = parseObject(value);
        for (const key of serverOptions) settings.set(key, text(options[key]));
        return;
      }
      case 'option:user:default': {
        const payload = parseObject(value);
        const key = text(payload.name);
        settings.set('user-default-options', JSON.stringify({ ...settings.object('user-default-options'), [key]: text(payload.value) }));
        return;
      }
      case 'option:peer': {
        const payload = parseObject(value);
        const id = text(payload.id);
        const key = text(payload.name);
        const peer = { ...settings.getPeer(id), [key]: text(payload.value) };
        if (payload.value == null) delete peer[key];
        settings.setPeer(id, peer);
        return;
      }
      case 'fav': {
        const favorites: unknown = JSON.parse(value);
        if (!Array.isArray(favorites) || !favorites.every((id) => typeof id === 'string')) {
          throw new TypeError('Expected a list of peer IDs');
        }
        settings.set('fav', JSON.stringify(favorites));
        return;
      }
      case 'remove_peer':
        settings.removePeer(value);
        return;
      case 'query_onlines': return queryPresence(value);
      case 'fullscreen': return fullscreen(value);
      case 'load_ab':
        browser.onLoadAbFinished?.(settings.get('ab'));
        return;
      case 'save_ab':
        settings.set('ab', value);
        return;
      case 'clear_ab':
        settings.set('ab', '');
        return;
      case 'load_group':
        browser.onLoadGroupFinished?.(settings.get('group'));
        return;
      case 'save_group':
        settings.set('group', value);
        return;
      case 'clear_group':
        settings.set('group', '');
        return;
      case 'account_auth':
        accountAuthError = 'Browser account authorization is unavailable in this build.';
        return;
      case 'account_auth_cancel':
        accountAuthError = '';
        return;
      case 'write_terminal_clipboard':
        unavailable('terminal clipboard');
        return Promise.resolve(false);
      case 'session_add_sync': {
        closeSession();
        let id = '';
        let result: string;
        try {
          const payload = parseObject(value);
          id = text(payload.sessionId);
          result = createSession(payload);
        } catch (error) {
          result = error instanceof Error ? error.message : 'Could not open a remote session';
        }
        if (result) rejectedSession = { id, error: result };
        return result;
      }
      case 'session_start': {
        const request = parseObject(value);
        if (active && request.sessionId === active.session.request.sessionId) {
          active.session.start();
        } else if (rejectedSession && request.sessionId === rejectedSession.id) {
          const expected = rejectedSession;
          browser.requestAnimationFrame(() => {
            if (expected !== rejectedSession) return;
            event('msgbox', { type: 'error', title: 'Connection Error', text: expected.error, link: '' });
          });
        }
        return;
      }
      case 'session_close':
        if (value && (value === active?.session.request.sessionId || value === rejectedSession?.id)) closeSession();
        return;
      default: return unavailable(name);
    }
  }

  function writeSession(name: string, raw: unknown, extra: unknown): unknown {
    const value = text(raw);
    switch (name) {
      case 'option:flutter:peer': {
        const payload = parseObject(value);
        const key = text(payload.name);
        if (key) settings.set(`option:flutter:peer:${key}`, text(payload.value));
        return;
      }
      case 'reconnect': active?.session.reconnect(); return;
      case 'refresh':
        if (Number.isInteger(raw)) sendMisc({ $case: 'refresh_video_display', value: raw as number });
        else sendMisc({ $case: 'refresh_video', value: true });
        return;
      case 'login': {
        const payload = parseObject(value);
        active?.session.login({
          password: text(payload.password), osUsername: text(payload.os_username), osPassword: text(payload.os_password),
          remember: payload.remember === true,
        });
        return;
      }
      case 'send_2fa': {
        const payload = parseObject(value);
        active?.session.send2FA(text(payload.code));
        return;
      }
      case 'option:session': {
        const payload = extra != null ? { name: value, value: extra } : parseObject(value);
        active?.session.setOption(text(payload.name), text(payload.value));
        return;
      }
      case 'option:toggle': {
        const session = active?.session;
        if (!session) return;
        const enabled = session.getOption(value) !== 'Y';
        const option = enabled ? OptionMessage_BoolOption.Yes : OptionMessage_BoolOption.No;
        switch (value) {
          case 'view-only':
            active?.input.allow(!enabled && session.hasPermission('keyboard') && session.request.mode === ConnType.DEFAULT_CONN);
            sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ disable_keyboard: option }) });
            break;
          case 'show-remote-cursor': sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ show_remote_cursor: option }) }); break;
          case 'lock-after-session-end': sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ lock_after_session_end: option }) }); break;
          default: unavailable(value); return;
        }
        session.setOption(value, enabled ? 'Y' : '');
        return;
      }
      case 'image_quality': {
        const quality = value === 'best' ? ImageQuality.Best : value === 'low' ? ImageQuality.Low : ImageQuality.Balanced;
        active?.session.setOption('image_quality', value);
        sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ image_quality: quality }) });
        return;
      }
      case 'switch_display': {
        const payload = parseObject(value);
        const requested = Array.isArray(payload.value) ? [...new Set(payload.value.filter(Number.isInteger))] : [];
        if (!requested.length) return;
        if (requested.length > maxDisplayDecoders) {
          unavailable('viewing more than eight displays at once');
          return;
        }
        const displays = active?.video.selectDisplays(requested) ?? [];
        if (displays.length === 1) sendMisc({ $case: 'switch_display', value: SwitchDisplay.fromPartial({ display: displays[0] }) });
        else if (displays.length) sendMisc({ $case: 'capture_displays', value: CaptureDisplays.fromPartial({ set: displays }) });
        for (const display of displays) sendMisc({ $case: 'refresh_video_display', value: display });
        return;
      }
      case 'send_chat': sendMisc({ $case: 'chat_message', value: { text: value } }); return;
      case 'enter_or_leave': active?.input.enter(raw === true || raw === 'true'); return;
      case 'send_mouse': active?.input.mouse(parseObject(value)); return;
      case 'input_key': active?.input.inputKey(parseObject(value)); return;
      case 'flutter_key_event': active?.input.flutterKey(parseObject(value)); return;
      case 'input_string': active?.input.inputText(value); return;
      case 'ctrl_alt_del': active?.input.inputKey({ name: 'CtrlAltDel', press: 'true' }); return;
      case 'lock_screen': active?.input.inputKey({ name: 'LockScreen', press: 'true' }); return;
      case 'restart':
        if (active?.session.hasPermission('restart')) sendMisc({ $case: 'restart_remote_device', value: true });
        return;
      default: unavailable(name);
    }
  }

  browser.getByName = (name, arg = '') => stringResult(read(name, arg));
  browser.setByName = (name, value = '', extra?, sessionId = '') => write(name, value, extra, sessionId);
  browser.isMobile = () => /Android|iPhone|iPad|iPod|Mobile/i.test(browser.navigator.userAgent) ||
    (localPlatform === 'Mac OS' && browser.navigator.maxTouchPoints > 1);
  browser.getCursorShape = (_id, callback) => callback(0, 0, 0, 0, null);
  browser.reloadShortcuts = (config) => {
    settings.set('web-keyboard-shortcuts', JSON.stringify(parseObject(config), stringifyBigInt));
  };
  browser.init = async () => {
    await runtimeReady;
    if (initialized) return;
    initialized = true;
    browser.document.addEventListener('fullscreenchange', () => {
      browser.onFullscreenChanged?.(browser.document.fullscreenElement !== null);
    });
    browser.addEventListener('pagehide', () => {
      presenceQuery?.abort();
      closeSession();
    });
    browser.onInitFinished?.();
  };
  return runtimeReady;
}
