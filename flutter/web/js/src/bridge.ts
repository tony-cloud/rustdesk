import { AccountAuth } from './account';
import { AccountHttp } from './account_http';
import { AccountScope, type Authority } from './account_scope';
import { BrowserAudio, probeOpus } from './audio';
import { BrowserClipboard, TerminalClipboard } from './clipboard';
import { createTranslator, stringifyBigInt, stringResult, versionNumber } from './common';
import { BrowserSession } from './connection';
import { cryptoReady } from './crypto';
import { CursorShapes } from './cursors';
import { rendezvousEndpoint } from './endpoints';
import type { FileRelayStream } from './file_relay_socket';
import { BrowserFiles, type StreamingDownloadSlot } from './files';
import { appName, buildDate, version } from './generated/metadata';
import { CaptureDisplays, Misc, OptionMessage, OptionMessage_BoolOption, type SupportedDecoding, SwitchDisplay } from './generated/message';
import { ConnType, OnlineRequest, RendezvousMessage } from './generated/rendezvous';
import { languages } from './generated/translations';
import { BrowserInput, defaultKeyboardSource, flutterKeyboardSource } from './input';
import { hardwareKvmRequest } from './kvm';
import { ManagedLogin } from './managed_login';
import { isAdministratorTerminal } from './peer_controls';
import { browserPlatform, BrowserSettings, parseObject, previewApiServer, serverAddress, serverOptions, text, webDeviceName } from './settings';
import { ShortcutMatcher } from './shortcut_matcher';
import { probeSoftwareDecoders } from './software_decode';
import { savePicker } from './streaming_download';
import { BrowserTerminal } from './terminal';
import { BinarySocket } from './transport';
import { forgetBrowserGrants } from './trusted_devices';
import { BrowserVideo, maxDisplayDecoders, probeDecoders, sessionDecoding } from './video';
import { type VideoCapabilities, emptyDecoders, supportsCodec, wireCodecs } from './video_formats';

type CursorCallback = (hotx: number, hoty: number, width: number, height: number, pixels: Uint8Array | null) => void;

export interface RuntimeWindow extends Window {
  WebSocketStream?: FileRelayStream;
  isMobile?: () => boolean;
  init?: () => Promise<void>;
  getByName?: (name: string, arg?: string, sessionId?: string) => string;
  setByName?: (name: string, value?: unknown, extra?: unknown, sessionId?: string) => unknown;
  reloadShortcuts?: (config: string) => void;
  getCursorShape?: (id: string, callback: CursorCallback) => void;
  onInitFinished?: () => void;
  onAccountScopeChanged?: () => void;
  dialog?: (type: string, title: string, message: string) => void;
  onRegisteredEvent?: (message: string) => void;
  onGlobalEvent?: (message: string) => void;
  onLoadAbFinished?: (data: string) => void;
  onLoadGroupFinished?: (data: string) => void;
  onFullscreenChanged?: (enabled: boolean) => void;
  onVideoFrame?: ((display: number, frame: VideoFrame) => void) | null;
  onVideoFramesRetired?: (() => void) | null;
  onRgba?: (display: number, pixels: Uint8Array) => void;
  onCursorData?: (id: string, ...shape: Parameters<CursorCallback>) => void;
  onShortcutTriggered?: (action: string) => void;
}

interface ActiveSession {
  session: BrowserSession;
  input: BrowserInput;
  video: BrowserVideo;
  cursors: CursorShapes;
  audio?: BrowserAudio;
  clipboard?: BrowserClipboard;
  files?: BrowserFiles;
  terminal?: BrowserTerminal;
  auditAuthority?: Authority;
  auditRevision: number;
  auditGuid?: string;
  lastNote?: string;
}

function probePageMedia() {
  return Promise.all([
    probeDecoders(),
    typeof document === 'undefined' ? { video: emptyDecoders(), opus: false } : probeSoftwareDecoders(),
    probeOpus(),
  ]);
}

export function installBridge(browser: RuntimeWindow, networkDefaults: Record<string, string> = {}): Promise<void> {
  const settings = new BrowserSettings(browser.localStorage, browser.crypto, networkDefaults);
  const translator = createTranslator(browser);
  const accountScope = new AccountScope(settings, browser.location, networkOptions, (external) => {
    active?.files?.retireStream();
    settings.clearRecentChanges();
    if (external) accountAuth.serverChanged();
    browser.onAccountScopeChanged?.();
  });
  const accountAuth = new AccountAuth(browser, settings, accountScope);
  const accountHttp = new AccountHttp(browser, accountScope);
  const localPlatform = browserPlatform(browser.navigator.userAgent);
  const applePrimaryKey = ['Mac OS', 'iOS'].includes(localPlatform);
  const shortcuts = new ShortcutMatcher(applePrimaryKey, (action) => browser.onShortcutTriggered?.(action));
  const terminalClipboard = new TerminalClipboard(browser);
  const streamingDownloads: StreamingDownloadSlot = {};
  let capabilities: VideoCapabilities = { native: emptyDecoders(), software: emptyDecoders() };
  let mediaReady: ReturnType<typeof probePageMedia> | undefined;
  async function warmMedia() {
    if (mediaReady) return;
    try {
      mediaReady = probePageMedia();
      const [native, software] = await mediaReady;
      // A failed background load should leave the next video session free to retry.
      if (!native.ordinary.size && !software.video.ordinary.size) mediaReady = undefined;
    } catch (error) {
      mediaReady = undefined;
      console.debug('Could not preload media decoders', error);
    }
  }
  browser.addEventListener('flutter-first-frame', () => {
    const warmSession = () => {
      void cryptoReady().catch((error) => console.debug('Could not preload session encryption', error));
      void warmMedia();
    };
    if (browser.requestIdleCallback) browser.requestIdleCallback(warmSession, { timeout: 1000 });
    else browser.setTimeout(warmSession, 100);
  }, { once: true });
  const runtimeReady = Promise.all([translator.prepare(settings.get('option:local:lang')), redeemConsoleHandoff()]).then(() => {
    settings.identity();
  });
  let initialized = false;
  let active: ActiveSession | undefined;
  let rejectedSession: { id: string; error: string } | undefined;
  let presenceQuery: AbortController | undefined;

  function networkOptions() {
    return {
      rendezvous: settings.get('custom-rendezvous-server'), relay: settings.get('relay-server'),
      key: settings.get('key'), websocketPort: settings.get('websocket-port'),
    };
  }

  function updateNetwork(options: [string, string][]) {
    const previous = accountScope.authority();
    for (const [key, value] of options) settings.set(key, value);
    if (accountScope.clearOnChange(previous)) accountAuth.serverChanged();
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

  function warnLegacyInputSource(input: BrowserInput): void {
    if (input.needsLegacyInputSource()) {
      event('toast', { text: 'Switch to Input source 2 to use the keyboard with this remote version.' });
    }
  }

  function ownsLocalPaste(clipboard: BrowserClipboard | undefined, metaPressed: unknown): boolean {
    return metaPressed === applePrimaryKey && clipboard?.allowsLocalPaste() === true;
  }

  function rawEvent(name: string, content: Record<string, unknown>) {
    browser.onGlobalEvent?.(JSON.stringify({ ...content, name }, stringifyBigInt));
  }

  function closeSession() {
    rejectedSession = undefined;
    terminalClipboard.cancel();
    if (!active) return;
    active.input.close();
    active.audio?.close();
    active.clipboard?.close();
    active.session.close();
    active = undefined;
  }

  function createSession(payload: Record<string, unknown>): string {
    const id = text(payload.id).trim().replace(/\s+/g, '').replace(/[\\/]r$/, '');
    if (!id) return 'Enter the remote computer’s ID';
    if (!text(payload.sessionId)) return 'The remote session has no ID';
    let mode = ConnType.DEFAULT_CONN;
    if (payload.isViewCamera === true) mode = ConnType.VIEW_CAMERA;
    else if (payload.isFileTransfer === true) mode = ConnType.FILE_TRANSFER;
    else if (payload.isTerminal === true) mode = ConnType.TERMINAL;
    const loginMethod = text(payload.login_method);
    if (isAdministratorTerminal(loginMethod) && mode !== ConnType.TERMINAL) {
      return 'Select a terminal session';
    }
    const kvm = hardwareKvmRequest(loginMethod);
    if (kvm && mode !== ConnType.VIEW_CAMERA) return 'Select a hardware KVM session';
    const videoSession = mode === ConnType.DEFAULT_CONN || mode === ConnType.VIEW_CAMERA;
    const video = new BrowserVideo(browser, capabilities,
      (display) => session.send({ $case: 'misc', value: { union: { $case: 'refresh_video_display', value: display } } }),
      (message) => event('msgbox', { type: 'error', title: 'Remote video', text: message, link: '' }),
      () => session.updateDecoding(),
      kvm ? {
        frameDecoded: () => session.hardwareKvmFrameDecoded(),
        geometryMismatch: () => session.hardwareKvmGeometryMismatch(),
      } : undefined,
    );
    const decoding = (): SupportedDecoding => sessionDecoding(
      video.capabilities, session.getOption('codec-preference'), session.getOption('i444') === 'Y',
    );
    const input: BrowserInput = new BrowserInput(browser, (message) => session.send(message),
      (key) => shortcuts.consume(key), (meta) => ownsLocalPaste(clipboard, meta), (name) => {
        const saved = session.getOption(name);
        return (name === 'reverse_mouse_wheel' && !saved ? settings.userDefault(name) : saved) === 'Y';
      });
    input.setKeyboardSource(settings.get('option:local:input-source'));
    const cursors = new CursorShapes(browser, (id) => session.send({
      $case: 'misc', value: { union: { $case: 'request_cursor_data', value: id } },
    }));
    const clipboard: BrowserClipboard | undefined = mode === ConnType.DEFAULT_CONN ? new BrowserClipboard(browser,
      () => active?.session === session && session.hasPermission('clipboard') &&
        session.getOption('view-only') !== 'Y' && session.getOption('disable-clipboard') !== 'Y',
      () => input.hasFocus(), () => input.pasteClipboard(session.platform === 'Mac OS'), () => session.bufferedAmount,
      (packet) => session.send(packet), (message) => event('toast', { type: 'error', text: message }),
      (target) => input.ownsTextInput(target),
    ) : undefined;
    const files = mode === ConnType.FILE_TRANSFER ? new BrowserFiles(browser,
      (packet) => session.send(packet), () => session.bufferedAmount, event,
    ) : undefined;
    const terminal = mode === ConnType.TERMINAL ? new BrowserTerminal(
      (packet) => session.send(packet), rawEvent, (id) => session.setOption(session.terminalServiceOption, id),
    ) : undefined;
    const auditRevision = accountScope.revision;
    const auditAuthority = accountScope.authority();
    const addressBookOwner = accountScope.recentPeerOwner();
    const browserMedia = { audio: false, clipboard: clipboard !== undefined };
    const session: BrowserSession = new BrowserSession({
      id, sessionId: text(payload.sessionId), password: text(payload.password), mode,
      sharedPassword: payload.is_shared_password === true, loginMethod,
    }, networkOptions(), settings, {
      prepareMedia: videoSession ? async (signal) => {
        const [native, software, nativeAudio] = await (mediaReady ??= probePageMedia());
        signal.throwIfAborted();
        if (active?.session !== session) return;
        capabilities = { native, software: software.video };
        if (!wireCodecs.some((codec) => supportsCodec(capabilities, codec))) throw new Error('This browser cannot decode remote video');
        video.setCapabilities(capabilities);
        const softwareAudio = software.opus && typeof AudioContext === 'function';
        if (mode === ConnType.DEFAULT_CONN && !active.audio && (nativeAudio || softwareAudio)) {
          active.audio = new BrowserAudio(browser, nativeAudio, softwareAudio,
            () => session.hasPermission('audio') && session.getOption('disable-audio') !== 'Y',
            (message) => event('toast', { text: message }),
          );
          browserMedia.audio = true;
        }
      } : undefined,
      event: (name, content = {}) => {
        if (active?.session !== session) return;
        if (name === 'permission' && content.clipboard === false) clipboard?.clear();
        if (name === 'permission' && content.file === false) files?.revokeFilePermission();
        if (name === 'peer_info' && mode === ConnType.DEFAULT_CONN) {
          let additions: unknown;
          const rawAdditions = text(content.platform_additions);
          try {
            if (rawAdditions) additions = JSON.parse(rawAdditions);
          } catch {
            console.debug('Could not read the remote platform additions');
          }
          input.setPeer(text(content.platform), text(content.version), additions, session.getOption('keyboard_mode'));
          input.allow(session.hasPermission('keyboard') && session.getOption('view-only') !== 'Y');
        }
        event(name, content);
      },
      clear: () => {
        if (kvm && active?.session === session) browser.onVideoFramesRetired?.();
        input.allow(false);
        video.close();
        cursors.close();
        files?.clear();
        if (active?.session === session) active.audio?.clear();
        clipboard?.clear();
        terminal?.clear();
        terminalClipboard.cancel();
      },
      displayLayout: (layout, initial) => video.setDisplayLayout(layout, initial),
      videoSample: videoSession ? (elapsed) => video.sample(elapsed) : undefined,
      fileRelayStream: files ? () => {
        const Stream = browser.WebSocketStream;
        return typeof Stream === 'function' && savePicker(browser) ? Stream : undefined;
      } : undefined,
      waitForDownloadCapacity: files ? () => files.waitForDownloadCapacity() : undefined,
      addressBookOwner: () => accountScope.revision === auditRevision ? addressBookOwner : '',
      managedLogin: addressBookOwner ? new ManagedLogin(accountScope, accountHttp, auditRevision) : undefined,
      trustedDevice: {
        origin: browser.location.origin, owner: addressBookOwner,
        current: () => active?.session === session && accountScope.revision === auditRevision,
      },
      inputAllowed: (allowed) => {
        input.allow(allowed && mode === ConnType.DEFAULT_CONN && session.getOption('view-only') !== 'Y');
        warnLegacyInputSource(input);
      },
      media: (message) => {
        if (active?.session !== session) return;
        const packet = message.union;
        switch (packet?.$case) {
          case 'video_frame': video.push(packet.value); break;
          case 'cursor_data': cursors.add(packet.value); break;
          case 'cursor_id': event('cursor_id', { id: packet.value }); break;
          case 'cursor_position': event('cursor_position', { ...packet.value }); break;
          case 'clipboard': void clipboard?.receive([packet.value]); break;
          case 'multi_clipboards': void clipboard?.receive(packet.value.clipboards); break;
          case 'audio_frame': active.audio?.push(packet.value.data); break;
          case 'misc':
            if (packet.value.union?.$case === 'audio_format') active.audio?.format(packet.value.union.value);
            break;
          case 'terminal_response': terminal?.receive(packet.value); break;
          case 'file_action':
          case 'file_response': files?.receive(message); break;
        }
      },
    }, localPlatform, decoding, browserMedia,
    (server) => accountScope.revision === auditRevision && accountScope.matches(auditAuthority)
      ? accountScope.rendezvousToken(server) : '');
    active = { session, input, video, cursors, clipboard, files, terminal, auditAuthority, auditRevision };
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

  function auditServer(route: string): string {
    if (!active || active.auditRevision !== accountScope.revision || !['conn', 'conn/active'].includes(route) ||
      !accountScope.matches(active.auditAuthority) || !accountScope.token()) return '';
    const authority = active.auditAuthority;
    return authority && authority.issuer !== 'https://admin.rustdesk.com' ? `${authority.issuer}/api/audit/${route}` : '';
  }

  function read(name: string, arg: string): unknown {
    switch (name) {
      case 'app-name': return appName;
      case 'version': return version;
      case 'license_notices_url': return new URL('js/dist/LICENSES.txt', browser.document.baseURI).href;
      case 'build_date': return buildDate;
      case 'get_version_number': return versionNumber(arg);
      case 'my_id': return 'web';
      case 'my_name': return webDeviceName();
      case 'local_os': return localPlatform;
      case 'uuid': return settings.identity();
      case 'option': return settings.get(arg);
      case 'options': return Object.fromEntries(serverOptions.map((key) => [key, settings.get(key)]).filter(([, value]) => value));
      case 'option:local':
        if (arg === 'access_token') return accountScope.token();
        return settings.get(`option:local:${arg}`);
      case 'option:flutter:local':
      case 'option:flutter:peer':
      case 'envvar': return settings.get(`${name}:${arg}`);
      case 'option:user:default': return settings.userDefault(arg);
      case 'option:session': return active?.session.getOption(arg) ?? settings.userDefault(arg);
      case 'keyboard_mode': return active?.input.keyboardMode() ?? '';
      case 'keyboard_mode_supported': return active?.input.supportsKeyboardMode(arg) ?? false;
      case 'keyboard_local_paste': {
        const { sessionId, meta } = parseObject(arg);
        return !!active && sessionId === active.session.request.sessionId && ownsLocalPaste(active.clipboard, meta);
      }
      case 'image_quality': return active?.session.getOption('image_quality') ?? settings.userDefault('image_quality');
      case 'option:peer': {
        const payload = parseObject(arg);
        const key = text(payload.name);
        return text(settings.getPeer(text(payload.id))?.[key], settings.userDefault(key));
      }
      case 'option:toggle': return active?.session.getOption(arg) === 'Y';
      case 'remember': return active?.session.persistentPassword ?? false;
      case 'peer_control_attempt': return active?.session.peerControlAttempt ?? '';
      case 'can_elevate': return active?.session.peerControls?.canElevate ?? false;
      case 'can_auto_login': return active?.session.peerControls?.canAutoLogin ?? false;
      case 'can_enter_os_password': return active?.session.peerControls?.canEnterOsPassword ?? false;
      case 'translate': {
        const payload = parseObject(arg);
        return translator.translate(text(payload.locale), text(payload.text), settings.get('option:local:lang'));
      }
      case 'startup_font': return translator.startupFont(settings.get('option:local:lang'));
      case 'langs': return languages;
      case 'get_conn_status': return { status_num: active?.session.status ?? 0 };
      case 'api_server': return settings.apiServer(browser.location, arg);
      case 'preview_api_server': return previewApiServer(browser.location, arg);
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
      case 'new_stored_peers': {
        if (arg !== String(accountScope.revision)) return [];
        const owner = accountScope.recentPeerOwner();
        return owner ? settings.drainRecentChanges(owner) : [];
      }
      case 'load_recent_peers_for_ab': {
        const { revision, filter } = parseObject(arg);
        if (revision !== String(accountScope.revision) || !Array.isArray(filter) ||
          !filter.every((id) => typeof id === 'string')) return [];
        const owner = accountScope.recentPeerOwner();
        return owner ? settings.recentPeersForAddressBook(owner, filter) : [];
      }
      case 'load_fav_peers': {
        const favorites = settings.favorites();
        peerEvent(name, settings.recentPeers().filter((peer) => favorites.includes(peer.id)));
        return '';
      }
      case 'fullscreen': return browser.document.fullscreenElement ? 'Y' : 'N';
      case 'main_display': return { w: browser.screen.availWidth, h: browser.screen.availHeight, scaleFactor: browser.devicePixelRatio };
      case 'enable_trusted_devices': return active?.session.canTrustBrowser ? 'Y' : 'N';
      case 'verification_prompt': return active?.session.verificationPrompt ?? '';
      case 'can_reconnect_with_code': return active?.session.canReconnectWithCode ?? false;
      case 'alternative_codecs': return Object.fromEntries(wireCodecs.map((codec) => [codec.slice(0, -1),
        supportsCodec(active?.video.capabilities ?? capabilities, codec) && (active?.session.peerSupportsCodec(codec) ?? true)]));
      case 'account_auth_result': return accountAuth.result() ?? '';
      case 'account_scope_revision': return accountScope.revision;
      case 'resolve_avatar_url': {
        if (!arg) return '';
        const apiServer = settings.apiServer(browser.location);
        if (!apiServer) return '';
        const url = new URL(arg, `${apiServer}/`);
        return ['http:', 'https:'].includes(url.protocol) ? url.href : '';
      }
      case 'audit_server': return auditServer(arg);
      case 'audit_guid': return auditServer('conn') ? active?.auditGuid ?? '' : '';
      case 'last_audit_note': return auditServer('conn') ? active?.lastNote ?? '' : '';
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
    if (name === 'retire_streaming_download') {
      if (sessionId && sessionId === active?.session.request.sessionId) active.files?.retireStream(false);
      return;
    }
    if (name === 'download_single_file') {
      const current = active;
      if (!current?.files || !sessionId || current.session.request.sessionId !== sessionId) return false;
      const { session, files, auditRevision } = current;
      const attempt = session.peerControlAttempt;
      const canCancel = () => active === current && session.peerControlAttempt === attempt;
      const canDownload = () => canCancel() && session.hasPermission('file');
      if (!attempt || !canDownload() || session.canStreamDownload === undefined) return false;
      try {
        return files.startSingleDownload(parseObject(text(raw)), streamingDownloads, {
          current: () => canDownload() && session.canStreamDownload !== undefined && accountScope.revision === auditRevision,
          canCancel, uiCurrent: () => active === current,
          canStream: () => session.canStreamDownload === true,
        });
      } catch {
        return false;
      }
    }
    if (sessionId) {
      if (sessionId === active?.session.request.sessionId) return writeSession(name, raw, extra);
      return;
    }
    const value = text(raw);
    switch (name) {
      case 'forget_browser_grants':
        if (typeof extra === 'function') void forgetBrowserGrants().then(() => extra(true), () => extra(false));
        return;
      case 'option':
      case 'option:local':
      case 'option:flutter:local':
      case 'option:flutter:peer':
      case 'envvar': {
        const payload = parseObject(value);
        const key = text(payload.name);
        if (!key) throw new Error('Missing option name');
        if (name === 'envvar' && key === 'IS_TERMINAL_ADMIN') return;
        if (name === 'option:local') {
          if (key === 'input-source') {
            const source = text(payload.value);
            if (source !== defaultKeyboardSource && source !== flutterKeyboardSource) return;
            settings.set('option:local:input-source', source);
            if (active) {
              active.input.setKeyboardSource(source);
              warnLegacyInputSource(active.input);
            }
            return;
          }
          if (key === 'access_token') {
            const token = text(payload.value);
            if (!token && text(payload.revision) !== String(accountScope.revision)) return;
            if (!accountScope.save(token)) throw new Error('Sign in to your account again');
            return;
          }
          if ((key === 'user_info' || key === 'verifier') &&
            text(payload.revision) !== String(accountScope.revision)) return;
        }
        if (name === 'option' && serverOptions.includes(key)) updateNetwork([[key, text(payload.value)]]);
        else settings.set(name === 'option' ? key : `${name}:${key}`, text(payload.value));
        if (name === 'option:local' && key === 'lang') {
          void translator.prepare(text(payload.value)).then(() => { if (typeof extra === 'function') extra(); });
          return true;
        }
        return;
      }
      case 'options': {
        const options = parseObject(value);
        updateNetwork(serverOptions.map((key) => [key, text(options[key])]));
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
        if (key === 'alias') {
          const revision = text(payload.revision);
          if (revision && revision !== String(accountScope.revision)) return;
          const owner = revision ? accountScope.recentPeerOwner() : '';
          if (owner) peer.addressBookAliasOwner = owner;
          else delete peer.addressBookAliasOwner;
        }
        if (key === 'password' || key === 'password_salt') delete peer.addressBookPasswordOwner;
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
        if (text(extra) === String(accountScope.revision)) settings.set('ab', value);
        return;
      case 'clear_ab':
        settings.set('ab', '');
        return;
      case 'load_group':
        browser.onLoadGroupFinished?.(settings.get('group'));
        return;
      case 'save_group':
        if (text(extra) === String(accountScope.revision)) settings.set('group', value);
        return;
      case 'clear_group':
        settings.set('group', '');
        return;
      case 'account_auth': {
        const payload = parseObject(value);
        accountAuth.start(text(payload.op), payload.remember === true);
        return;
      }
      case 'account_auth_cancel':
        accountAuth.cancel();
        accountScope.cancelAttempt();
        return;
      case 'account_http': {
        if (typeof extra !== 'function') return;
        void accountHttp.request(parseObject(value)).then(
          (response) => {
            if (response.revision === accountScope.revision) extra(JSON.stringify(response), null);
            else extra(null, 'The account server changed. Sign in again.');
          },
          (error: unknown) => extra(null, error instanceof Error ? error.message : 'The API request failed'),
        );
        return;
      }
      case 'prepare_terminal_clipboard':
        if (active?.terminal && active.session.hasPermission('clipboard')) terminalClipboard.prepare();
        return;
      case 'finish_terminal_clipboard': terminalClipboard.finish(value === 'true'); return;
      case 'cancel_terminal_clipboard': terminalClipboard.cancel(); return;
      case 'write_terminal_clipboard':
        return active?.terminal && active.session.hasPermission('clipboard')
          ? terminalClipboard.write(value, extra === true) : Promise.resolve(false);
      case 'cursor': {
        let cursor = 'auto';
        if (value !== 'auto') {
          const custom = parseObject(value);
          const url = text(custom.url);
          if (url.startsWith('blob:') || url.startsWith('data:image/png;base64,')) {
            cursor = `url("${url.replaceAll('"', '%22')}") ${Number(custom.hotx)} ${Number(custom.hoty)}, auto`;
          }
        }
        for (const element of browser.document.querySelectorAll<HTMLElement>('flutter-view')) element.style.cursor = cursor;
        return;
      }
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
    const controls = active?.session.peerControls;
    switch (name) {
      case 'option:flutter:peer': {
        const payload = parseObject(value);
        const key = text(payload.name);
        if (key) settings.set(`option:flutter:peer:${key}`, text(payload.value));
        return;
      }
      case 'reconnect': active?.session.reconnect(); return;
      case 'reconnect_with_code': active?.session.reconnectWithCode(value); return;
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
        active?.session.send2FA(text(payload.code), payload.trust_this_device === true);
        return;
      }
      case 'option:session': {
        const payload = extra != null ? { name: value, value: extra } : parseObject(value);
        const key = text(payload.name);
        const valueToSave = text(payload.value);
        if (key === 'keyboard_mode' && !active?.input.setKeyboardMode(valueToSave)) return;
        active?.session.setOption(key, valueToSave);
        return;
      }
      case 'option:toggle': {
        const session = active?.session;
        if (!session) return;
        const enabled = session.getOption(value) !== 'Y';
        const option = enabled ? OptionMessage_BoolOption.Yes : OptionMessage_BoolOption.No;
        switch (value) {
          case 'block-input': controls?.blockLocalInput(true); return;
          case 'unblock-input': controls?.blockLocalInput(false); return;
          case 'privacy-mode': controls?.togglePrivacy('', enabled); return;
          case 'hide-toolbar':
          case 'zoom-cursor':
          case 'show-quality-monitor':
          case 'i444':
          case 'allow_swap_key':
          case 'swap-left-right-mouse':
          case 'collapse_toolbar': break;
          case 'view-only':
            if (enabled) active?.clipboard?.clear();
            if (active) {
              active.input.allow(!enabled && session.hasPermission('keyboard') && session.request.mode === ConnType.DEFAULT_CONN);
              warnLegacyInputSource(active.input);
            }
            sendMisc({ $case: 'option', value: OptionMessage.fromPartial({
              disable_keyboard: option,
              ...(active?.clipboard ? {
                disable_clipboard: enabled || session.getOption('disable-clipboard') === 'Y'
                  ? OptionMessage_BoolOption.Yes : OptionMessage_BoolOption.No,
              } : {}),
            }) });
            break;
          case 'show-remote-cursor': sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ show_remote_cursor: option }) }); break;
          case 'lock-after-session-end': sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ lock_after_session_end: option }) }); break;
          case 'disable-audio': sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ disable_audio: option }) }); break;
          case 'disable-clipboard':
            if (active?.clipboard && session.getOption('view-only') === 'Y') return;
            if (enabled) active?.clipboard?.clear();
            sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ disable_clipboard: option }) });
            break;
          case 'follow-remote-cursor': sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ follow_remote_cursor: option }) }); break;
          case 'follow-remote-window': sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ follow_remote_window: option }) }); break;
          case 'show-my-cursor': sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ show_my_cursor: option }) }); break;
          default: unavailable(value); return;
        }
        session.setOption(value, enabled ? 'Y' : '');
        return;
      }
      case 'image_quality': active?.session.changeImageQuality(value); return;
      case 'change_prefer_codec': active?.session.updateDecoding(); return;
      case 'custom-fps': {
        const fps = Number(raw);
        if (!Number.isFinite(fps) || fps < 1 || fps > 240) return;
        active?.session.setOption('custom-fps', String(fps));
        sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ custom_fps: Math.trunc(fps) }) });
        return;
      }
      case 'custom_image_quality': {
        const quality = Number(raw);
        if (!Number.isFinite(quality) || quality < 0 || quality > 4096) return;
        active?.session.setOption('custom_image_quality', String(quality));
        sendMisc({ $case: 'option', value: OptionMessage.fromPartial({ custom_image_quality: Math.trunc(quality) << 8 }) });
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
        if (displays.length) controls?.selectDisplays(displays);
        if (displays.length === 1) sendMisc({ $case: 'switch_display', value: SwitchDisplay.fromPartial({ display: displays[0] }) });
        else if (displays.length) sendMisc({ $case: 'capture_displays', value: CaptureDisplays.fromPartial({ set: displays }) });
        for (const display of displays) sendMisc({ $case: 'refresh_video_display', value: display });
        return;
      }
      case 'change_resolution': {
        const payload = parseObject(value);
        controls?.changeResolution(payload.display, payload.width, payload.height);
        return;
      }
      case 'toggle_privacy_mode':
      case 'toggle_virtual_display': {
        const payload = parseObject(value);
        if (typeof payload.on !== 'boolean') return;
        if (name === 'toggle_privacy_mode') controls?.togglePrivacy(text(payload.impl_key), payload.on);
        else controls?.toggleVirtualDisplay(payload.index, payload.on);
        return;
      }
      case 'selected_sid': controls?.selectWindowsSession(value); return;
      case 'elevate_direct': controls?.elevate(); return;
      case 'elevate_with_logon': {
        const payload = parseObject(value);
        controls?.elevate({ username: text(payload.username), password: text(payload.password) });
        return;
      }
      case 'input_os_password': controls?.osPassword(value, extra === true); return;
      case 'send_chat': sendMisc({ $case: 'chat_message', value: { text: value } }); return;
      case 'enter_or_leave': active?.input.enter(raw === true || raw === 'true'); return;
      case 'send_mouse': {
        const payload = parseObject(value);
        if (active?.session.isHardwareKvm) active.session.hardwareKvmInput(payload, browser.document.hasFocus());
        else if (!payload.hardware_kvm) active?.input.mouse(payload);
        return;
      }
      case 'send_pointer': active?.input.pointer(parseObject(value)); return;
      case 'input_key': active?.input.inputKey(parseObject(value)); return;
      case 'flutter_key_event': active?.input.flutterKey(parseObject(value)); return;
      case 'input_string': active?.input.inputText(value); return;
      case 'ctrl_alt_del': active?.input.inputKey({ name: 'CtrlAltDel', press: 'true' }); return;
      case 'lock_screen': active?.input.inputKey({ name: 'LockScreen', press: 'true' }); return;
      case 'restart':
        if (active?.session.hasPermission('restart')) sendMisc({ $case: 'restart_remote_device', value: true });
        return;
      case 'audit_guid':
        if (active && auditServer('conn')) {
          if (!value) active.lastNote = undefined;
          // Only sessions that never had a GUID can use the legacy note endpoint.
          if (value || active.auditGuid !== undefined) active.auditGuid = value;
        }
        return;
      case 'send_note': {
        const current = active;
        const url = auditServer('conn');
        if (!current || !url) return;
        const guid = current.auditGuid;
        const failed = () => event('toast', { text: 'Could not save the session note' });
        if (guid === '') return failed();
        const attempt = current.session.peerControlAttempt;
        const canReport = () => current === active && current.session.peerControlAttempt === attempt &&
          auditServer('conn') === url && (!guid || guid === current.auditGuid);
        void accountHttp.request({
          url: guid ? url.replace(/\/conn$/, '') : url, method: guid ? 'put' : 'post',
          revision: String(current.auditRevision), header: JSON.stringify({ 'Content-Type': 'application/json', Authorization: `Bearer ${accountScope.token()}` }),
          body: JSON.stringify(guid ? { guid, note: value } :
            { id: current.session.request.id, session_id: Number(current.session.sessionId), note: value }),
        }).then((response) => {
          if (response.status_code < 200 || response.status_code >= 300) throw new Error('Could not save the session note');
          if (canReport()) current.lastNote = value;
        }).catch(() => {
          if (canReport()) failed();
        });
        return;
      }
      case 'open_terminal':
      case 'send_terminal_input':
      case 'resize_terminal':
      case 'close_terminal':
        return active?.terminal?.command(name, parseObject(value));
      case 'cancel_job':
        if (extra === true) return typeof raw === 'number' && (active?.files?.cancelStream(raw) ?? false);
        return active?.files?.action(name, { id: raw });
      case 'read_remote_dir':
      case 'send_files':
      case 'send_local_files':
      case 'confirm_override_file':
      case 'remove_file':
      case 'read_dir_to_remove_recursive':
      case 'remove_all_empty_dirs':
      case 'create_dir':
      case 'rename_file':
        return active?.files?.action(name, parseObject(value));
      case 'select_files': return active?.files?.selectDirectories(raw === true);
      default: unavailable(name);
    }
  }

  browser.getByName = (name, arg = '', sessionId = '') =>
    !sessionId || sessionId === active?.session.request.sessionId ? stringResult(read(name, arg)) : '';
  browser.setByName = (name, value = '', extra?, sessionId = '') => write(name, value, extra, sessionId);
  browser.isMobile = () => /Android|iPhone|iPad|iPod|Mobile/i.test(browser.navigator.userAgent) ||
    (localPlatform === 'Mac OS' && browser.navigator.maxTouchPoints > 1);
  browser.getCursorShape = (id, callback) => {
    if (active) active.cursors.get(id, callback);
    else callback(0, 0, 0, 0, null);
  };
  browser.reloadShortcuts = (config) => {
    shortcuts.reload(config);
  };
  async function redeemConsoleHandoff(): Promise<void> {
    const rawHash = browser.location?.hash ?? '';
    const rawSearch = browser.location?.search ?? '';
    const hashParams = new URLSearchParams(rawHash.replace(/^#/, ''));
    const searchParams = new URLSearchParams(rawSearch.replace(/^\?/, ''));
    const fromHash = hashParams.get('handoff')?.trim() ?? '';
    const fromSearch = searchParams.get('handoff')?.trim() ?? '';
    const code = fromHash || fromSearch;
    if (!code) return;
    if (fromHash) hashParams.delete('handoff');
    if (fromSearch) searchParams.delete('handoff');
    try {
      const nextSearch = searchParams.toString();
      const nextHash = hashParams.toString();
      const cleanUrl = `${browser.location.pathname}${nextSearch ? `?${nextSearch}` : ''}${nextHash ? `#${nextHash}` : ''}`;
      browser.history?.replaceState?.(null, '', cleanUrl);
    } catch {
      // Ignore history restrictions.
    }
    const baseIssuer = settings.get('api-server').trim() || browser.location.origin;
    let redeemUrl: URL;
    try {
      redeemUrl = new URL('/api/webclient/handoff/redeem', `${baseIssuer.replace(/\/$/, '')}/`);
      const local = ['localhost', '127.0.0.1', '[::1]'].includes(redeemUrl.hostname);
      if (redeemUrl.protocol !== 'https:' && !(local && redeemUrl.protocol === 'http:')) return;
    } catch {
      return;
    }
    const request = new AbortController();
    const timeout = setTimeout(() => request.abort(), 10_000);
    try {
      const response = await browser.fetch(redeemUrl.toString(), {
        method: 'POST',
        signal: request.signal,
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ code }),
      });
      if (!response.ok) return;
      const body = parseObject(await response.text());
      if (request.signal.aborted) return;
      const token = text(body.access_token);
      if (!token) return;
      const issuer = text(body.issuer).replace(/\/$/, '');
      const rendezvous = text(body.rendezvous);
      const relay = text(body.relay);
      const key = text(body.key);
      if (issuer) settings.set('api-server', issuer);
      if (rendezvous) settings.set('custom-rendezvous-server', rendezvous);
      if (relay) settings.set('relay-server', relay);
      if (key) settings.set('key', key);
      const authority = accountScope.authority();
      if (!authority || !accountScope.applyHandoff(authority, token)) return;
      if (body.user && typeof body.user === 'object' && !Array.isArray(body.user)) {
        settings.set('option:local:user_info', JSON.stringify(body.user));
      }
    } catch {
      // Ignore transient handoff errors; user can still sign in manually.
    } finally {
      clearTimeout(timeout);
    }
  }

  browser.init = async () => {
    await runtimeReady;
    if (initialized) return;
    initialized = true;
    browser.document.addEventListener('fullscreenchange', () => {
      browser.onFullscreenChanged?.(browser.document.fullscreenElement !== null);
    });
    browser.addEventListener('storage', (event) => {
      void accountScope.revision;
      if (event.key === 'option:local:lang' || event.key === null) {
        void translator.prepare(settings.get('option:local:lang'));
      }
    });
    browser.addEventListener('blur', () => active?.session.releaseHardwareKvm());
    browser.addEventListener('pagehide', () => {
      presenceQuery?.abort();
      accountAuth.cancel();
      closeSession();
    });
    browser.onInitFinished?.();
  };
  return runtimeReady;
}
