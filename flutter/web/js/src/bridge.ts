import { stringifyBigInt, stringResult, translate, versionNumber } from './common';
import { cryptoReady } from './crypto';
import { appName, buildDate, version } from './generated/metadata';
import { languages } from './generated/translations';
import { browserPlatform, BrowserSettings, parseObject, serverAddress, serverOptions, text, webDeviceName } from './settings';

type CursorCallback = (hotx: number, hoty: number, width: number, height: number, pixels: Uint8Array | null) => void;
const sessionUnavailable = 'Remote sessions are unavailable in this source build.';

export interface RuntimeWindow extends Window {
  isMobile?: () => boolean;
  init?: () => Promise<void>;
  getByName?: (name: string, arg?: string) => string;
  setByName?: (name: string, value?: string, extra?: unknown) => unknown;
  reloadShortcuts?: (config: string) => void;
  getCursorShape?: (id: string, callback: CursorCallback) => void;
  onInitFinished?: () => void;
  dialog?: (type: string, title: string, message: string) => void;
  onRegisteredEvent?: (message: string) => void;
  onGlobalEvent?: (message: string) => void;
  onLoadAbFinished?: (data: string) => void;
  onLoadGroupFinished?: (data: string) => void;
  onFullscreenChanged?: (enabled: boolean) => void;
}

export function installBridge(browser: RuntimeWindow): Promise<void> {
  const settings = new BrowserSettings(browser.localStorage, browser.crypto);
  const localPlatform = browserPlatform(browser.navigator.userAgent);
  const runtimeReady = cryptoReady.then(() => { settings.identity(); });
  let initialized = false;
  let accountAuthError = '';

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
      case 'option:user:default':
      case 'option:session': return settings.userDefault(arg);
      case 'image_quality': return settings.userDefault('image_quality');
      case 'option:peer': {
        const payload = parseObject(arg);
        const key = text(payload.name);
        return text(settings.getPeer(text(payload.id))?.[key], settings.userDefault(key));
      }
      case 'option:toggle':
      case 'remember': return false;
      case 'translate': {
        const payload = parseObject(arg);
        return translate(text(payload.locale), text(payload.text), settings.get('option:local:lang'));
      }
      case 'langs': return languages;
      case 'get_conn_status': return { status_num: 0 };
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
      case 'alternative_codecs': return { vp8: false, vp9: false, av1: false, h264: false, h265: false };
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
      case 'conn_session_id':
      case 'last_audit_note':
      case 'login_method':
      case 'platform': return '';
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

  function write(name: string, value: string, _extra: unknown): unknown {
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
      case 'query_onlines':
        browser.onRegisteredEvent?.(JSON.stringify({ name: 'callback_query_onlines', onlines: '', offlines: '' }));
        return;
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
      case 'session_add_sync': return sessionUnavailable;
      case 'session_start':
        browser.requestAnimationFrame(() => browser.onGlobalEvent?.(JSON.stringify({
          name: 'msgbox', type: 'error', title: 'Connection Error', text: sessionUnavailable, link: '', hasRetry: '',
        })));
        return;
      case 'session_close': return;
      case 'write_terminal_clipboard':
        unavailable('terminal clipboard');
        return Promise.resolve(false);
      default: unavailable(name);
    }
  }

  browser.getByName = (name, arg = '') => stringResult(read(name, arg));
  browser.setByName = (name, value = '', extra?) => write(name, value, extra);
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
    browser.onInitFinished?.();
  };
  return runtimeReady;
}
