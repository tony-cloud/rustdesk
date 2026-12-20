import { versionNumber } from './common';
import {
  BackNotification_BlockInputState as BlockState,
  BackNotification_PrivacyModeState as PrivacyState,
  ControlKey, KeyboardMode, OptionMessage, OptionMessage_BoolOption, SwitchDisplay,
  type Message, type MessageBox, type Misc, type PeerInfo, type Resolution, type WindowsSession,
} from './generated/message';
import { ConnType } from './generated/rendezvous';

type Command = NonNullable<Message['union']>;
type MiscCommand = NonNullable<Misc['union']>;

const modernControls = versionNumber('1.2.4');
const peerOsLogin = versionNumber('1.5.1');
const multiDisplayPrivacy = versionNumber('1.4.8');
const legacyPrivacy = 'privacy_mode_impl_mag';
const captureExclusionPrivacy = 'privacy_mode_impl_exclude_from_capture';

const leftButton = 1 << 3;
const rightButton = 2 << 3;
const mouseDown = 1;
const mouseUp = 2;

interface PeerControlIO {
  active(): boolean;
  permission(name: string): boolean;
  option(name: string): string;
  send(command: Command): void;
  event(name: string, content?: Record<string, unknown>): void;
  closeForPrivacy(): void;
}

interface PasswordAction {
  password: string;
  automatic: boolean;
  timer?: ReturnType<typeof setTimeout>;
}

function platformAdditions(value: string): Record<string, unknown> | undefined {
  try {
    const decoded: unknown = JSON.parse(value);
    if (decoded && typeof decoded === 'object' && !Array.isArray(decoded)) return decoded as Record<string, unknown>;
  } catch {
    // Capability snapshots from older or incompatible peers may be absent or malformed.
  }
  return undefined;
}

export function isAdministratorTerminal(loginMethod: string): boolean {
  return loginMethod === 'terminal-admin' || loginMethod === 'terminal-admin-request-approval';
}

export function isApprovalLogin(loginMethod: string): boolean {
  return loginMethod === 'request-approval' || loginMethod === 'terminal-admin-request-approval';
}

export class BrowserPeerControls {
  private peer?: PeerInfo;
  private additions: Record<string, unknown> = {};
  private capabilitiesVersion = 0;
  private currentDisplay = 0;
  private selectedDisplays: readonly number[] = [];
  private readonly resolutions = new Map<number, readonly Resolution[]>();
  private windowsSessions: readonly WindowsSession[] = [];
  private confirmedPrivacy = '';
  private privacyRequest?: { impl: string; on: boolean };
  private virtualDisplayRequested = false;
  private blockRequest?: boolean;
  private portableServiceRunning?: boolean;
  private elevationPending = false;
  private passwordAction?: PasswordAction;

  constructor(private readonly mode: ConnType, private readonly io: PeerControlIO) {}

  private get remote(): boolean {
    return this.mode === ConnType.DEFAULT_CONN && this.io.active();
  }

  private get keyboard(): boolean {
    return this.remote && this.io.permission('keyboard') && this.io.option('view-only') !== 'Y';
  }

  private get windows(): boolean { return this.peer?.platform === 'Windows'; }

  private get portable(): boolean { return this.windows && this.additions.is_installed === false; }

  get canElevate(): boolean {
    return this.keyboard && this.portable && this.peer?.sas_enabled === false &&
      this.portableServiceRunning !== true && !this.elevationPending;
  }

  get canAutoLogin(): boolean {
    return this.keyboard && this.io.option('lock-after-session-end') === 'Y' &&
      (this.windows || this.peer?.platform === 'Mac OS') && this.capabilitiesVersion >= peerOsLogin;
  }

  get canEnterOsPassword(): boolean {
    return this.keyboard && this.peer !== undefined && this.peer.platform !== 'iOS';
  }

  get privacyImplementation(): string { return this.confirmedPrivacy; }

  private get idd(): unknown { return this.windows && this.additions.is_installed === true && this.additions.idd_impl; }

  initialize(info: PeerInfo): void {
    if (!this.remote) return;
    this.peer = info;
    this.additions = platformAdditions(info.platform_additions) ?? {};
    this.capabilitiesVersion = versionNumber(info.version);
    this.currentDisplay = info.current_display;
    this.selectedDisplays = [this.currentDisplay];
    this.resolutions.set(this.currentDisplay, info.resolutions?.resolutions ?? []);
    if (this.windows) this.windowsSessions = info.windows_sessions?.sessions ?? [];
  }

  offerWindowsSessions(): void {
    if (!this.remote || this.windowsSessions.length === 0) return;
    this.io.event('set_multiple_windows_session', {
      windows_sessions: this.windowsSessions.map(({ sid, name }) => ({ sid: String(sid), name })),
    });
  }

  syncPeer(info: PeerInfo): void {
    if (!this.remote || !this.peer) return;
    for (const [index, display] of this.peer.displays.entries()) {
      if (!info.displays[index] || display.name !== info.displays[index].name) this.resolutions.delete(index);
    }
    this.peer = { ...this.peer, displays: info.displays };
    if (info.resolutions) this.resolutions.set(info.current_display, info.resolutions.resolutions);
    const additions = platformAdditions(info.platform_additions);
    if (additions || !info.platform_additions) {
      // Display snapshots omit these counts when no virtual display is active.
      delete this.additions.rustdesk_virtual_displays;
      delete this.additions.amyuni_virtual_displays;
      Object.assign(this.additions, additions);
    }
  }

  selectDisplays(displays: readonly number[]): void {
    if (this.remote) this.selectedDisplays = displays;
  }

  syncDisplay(display: SwitchDisplay): void {
    if (!this.remote) return;
    if (this.capabilitiesVersion < modernControls) this.currentDisplay = display.display;
    this.resolutions.set(display.display, display.resolutions?.resolutions ?? []);
  }

  permissionChanged(): void {
    if (!this.remote) return;
    if (!this.keyboard) {
      this.cancelPassword();
      this.elevationPending = false;
      this.dismissElevation();
      this.io.event('cancel_msgbox', { tag: 'web-os-password' });
    }
    if (!this.keyboard || !this.io.permission('privacy_mode')) this.privacyRequest = undefined;
    if (!this.keyboard || !this.io.permission('block_input')) this.blockRequest = undefined;
  }

  retire(): void {
    this.cancelPassword();
    if (this.mode === ConnType.DEFAULT_CONN || this.mode === ConnType.TERMINAL) {
      this.io.event('web_peer_controls_reset');
    }
  }

  changeResolution(display: unknown, width: unknown, height: unknown): void {
    if (!this.keyboard || !this.peer || !['Windows', 'Linux', 'Mac OS'].includes(this.peer.platform) ||
      typeof display !== 'number' || !this.peer.displays[display] ||
      typeof width !== 'number' || width <= 0 || typeof height !== 'number' || height <= 0 ||
      !this.resolutions.get(display)?.some((size) => size.width === width && size.height === height)) return;
    const resolution = { width, height };
    if (this.capabilitiesVersion >= modernControls) {
      this.send({ $case: 'change_display_resolution', value: { display, resolution } });
    } else if (display === this.currentDisplay) {
      this.send({ $case: 'change_resolution', value: resolution });
    }
  }

  togglePrivacy(impl: string, on: boolean): void {
    if (!this.remote || this.io.option('view-only') === 'Y' || this.privacyRequest) return;
    const modern = this.capabilitiesVersion >= modernControls;
    if (on) {
      const linuxPrivacy = this.peer?.platform === 'Linux' && impl === 'privacy_mode_impl_linux';
      if (!this.keyboard || !this.io.permission('privacy_mode') || !this.peer?.features?.privacy_mode ||
        (!this.windows && this.peer.platform !== 'Mac OS' && !linuxPrivacy)) return;
      const advertised = this.additions.supported_privacy_mode_impl;
      if (Array.isArray(advertised)) {
        if (!impl || !advertised.some((value: unknown) => Array.isArray(value) && value[0] === impl)) return;
      } else if (impl && impl !== legacyPrivacy) return;
      if (!modern && impl && impl !== legacyPrivacy) return;
      if (impl === 'privacy_mode_impl_virtual_display' && this.idd !== 'rustdesk_idd' && this.idd !== 'amyuni_idd') return;
      const selected = impl || legacyPrivacy;
      const multipleDisplays = linuxPrivacy || this.peer.platform === 'Mac OS' || (this.windows &&
        this.capabilitiesVersion >= multiDisplayPrivacy &&
        (selected === legacyPrivacy || selected === captureExclusionPrivacy));
      if (!multipleDisplays && (this.selectedDisplays.length !== 1 || this.selectedDisplays[0] !== 0)) return;
    } else {
      if (!modern && !this.keyboard) return;
      if (!this.confirmedPrivacy || (impl && this.confirmedPrivacy !== impl)) return;
      impl = this.confirmedPrivacy;
    }
    this.privacyRequest = { impl, on };
    if (modern) this.send({ $case: 'toggle_privacy_mode', value: { impl_key: impl, on } });
    else this.send({ $case: 'option', value: OptionMessage.fromPartial({ privacy_mode: this.boolOption(on) }) });
  }

  toggleVirtualDisplay(display: unknown, on: boolean): void {
    if (!this.remote || this.confirmedPrivacy || this.privacyRequest?.on || typeof display !== 'number') return;
    const all = display === -1 && !on;
    if (this.idd === 'rustdesk_idd') {
      if (!all && (!Number.isInteger(display) || display < 1 || display > 4)) return;
      const attached = this.additions.rustdesk_virtual_displays;
      if (!all && (Array.isArray(attached) && attached.includes(display)) === on) return;
    } else if (this.idd === 'amyuni_idd') {
      if (!all && display !== 0) return;
      const count = this.additions.amyuni_virtual_displays ?? 0;
      if (!all && (typeof count !== 'number' || (on ? count >= 4 : count <= 0))) return;
    } else return;
    this.virtualDisplayRequested = true;
    this.send({ $case: 'toggle_virtual_display', value: { display, on } });
  }

  blockLocalInput(on: boolean): void {
    if (!this.keyboard || !this.windows || !this.io.permission('block_input')) return;
    this.blockRequest = on;
    this.send({ $case: 'option', value: OptionMessage.fromPartial({ block_input: this.boolOption(on) }) });
    this.io.event('update_block_input_state', { input_state: 'unknown' });
  }

  elevate(logon?: { username: string; password: string }): void {
    if (!this.canElevate || (logon && (!logon.username.trim() || !logon.password))) return;
    this.elevationPending = true;
    this.send({ $case: 'elevation_request', value: { union: logon
      ? { $case: 'logon', value: logon } : { $case: 'direct', value: true } } });
  }

  selectWindowsSession(sid: string): void {
    if (!this.remote || !this.windows || !/^\d{1,10}$/.test(sid)) return;
    const parsed = Number(sid);
    if (parsed > 0xffffffff || !this.windowsSessions.some((session) => session.sid === parsed)) return;
    this.windowsSessions = [];
    this.send({ $case: 'selected_sid', value: parsed });
  }

  osPassword(password: string, automatic = false): void {
    if (!this.canEnterOsPassword || (automatic && (!password || !this.canAutoLogin))) return;
    this.cancelPassword();
    const action: PasswordAction = { password, automatic };
    this.passwordAction = action;
    this.mouse(leftButton | mouseUp);
    this.after(action, 50, () => {
      this.mouse(0);
      this.after(action, 50, () => {
        this.mouse(0, 3, 3);
        this.after(action, 50, () => {
          const button = action.password ? leftButton : rightButton;
          this.mouse(button | mouseDown);
          this.mouse(button | mouseUp);
          if (action.password) this.after(action, 1200, () => this.sendPassword(action));
          else this.cancelPassword();
        });
      });
    });
  }

  private after(action: PasswordAction, delay: number, run: () => void): void {
    action.timer = setTimeout(() => {
      if (this.passwordAction !== action) return;
      if (this.keyboard && (!action.automatic || this.canAutoLogin)) run();
      else this.cancelPassword();
    }, delay);
  }

  private mouse(mask: number, x = 0, y = 0): void {
    this.io.send({ $case: 'mouse_event', value: { mask, x, y, modifiers: [] } });
  }

  private sendPassword(action: PasswordAction): void {
    const password = action.password;
    this.cancelPassword();
    if (action.automatic) {
      this.io.send({ $case: 'os_login', value: { username: '', password } });
      return;
    }
    const key = { press: true, down: false, mode: KeyboardMode.Legacy, modifiers: [] };
    this.io.send({ $case: 'key_event', value: { ...key, union: { $case: 'seq', value: password } } });
    if (this.keyboard) this.io.send({ $case: 'key_event', value: { ...key, union: { $case: 'control_key', value: ControlKey.Return } } });
  }

  private cancelPassword(): void {
    if (!this.passwordAction) return;
    clearTimeout(this.passwordAction.timer);
    this.passwordAction.password = '';
    this.passwordAction = undefined;
  }

  receive(command: MiscCommand): void {
    if (!this.remote) return;
    if (command.$case === 'back_notification') {
      const { union, details, impl_key } = command.value;
      if (union?.$case === 'privacy_mode_state') this.receivePrivacy(union.value, impl_key, details);
      if (union?.$case === 'block_input_state') this.receiveBlock(union.value, details);
      return;
    }
    if (!this.portable || !this.keyboard) return;
    switch (command.$case) {
      case 'portable_service_running':
        this.portableServiceRunning = command.value;
        this.io.event('portable_service_running', { running: command.value });
        if (command.value) {
          const requested = this.elevationPending;
          this.elevationPending = false;
          this.dismissElevation();
          if (requested) this.io.event('toast', { text: 'Elevate successfully' });
        }
        break;
      case 'elevation_response':
        if (!this.elevationPending) return;
        if (command.value) {
          this.elevationPending = false;
          this.io.event('cancel_msgbox', { tag: 'wait-uac' });
          this.msgbox('elevation-error', 'Elevation Error', command.value);
        } else this.msgbox('wait-uac', 'Wait', 'wait_accept_uac_tip');
        break;
      case 'uac':
        this.elevationNotice('on-uac', command.value, 'Please wait for confirmation of UAC...');
        break;
      case 'foreground_window_elevated':
        this.elevationNotice('on-foreground-elevated', command.value, 'elevated_foreground_window_tip');
        break;
    }
  }

  receiveMessageBox(message: MessageBox): void {
    if (!this.remote || !this.virtualDisplayRequested || message.title !== 'Virtual display') return;
    this.virtualDisplayRequested = false;
    this.msgbox('nook-nocancel-hasclose', 'Virtual display', message.text);
  }

  private receivePrivacy(state: PrivacyState, impl: string, details: string): void {
    if (state === PrivacyState.PrvOnByOther) {
      this.io.closeForPrivacy();
      return;
    }
    if (state === PrivacyState.PrvOffByPeer || state === PrivacyState.PrvOffUnknown) {
      if (impl && this.confirmedPrivacy && impl !== this.confirmedPrivacy) return;
      if (this.privacyRequest?.on === false) this.privacyRequest = undefined;
      if (this.confirmedPrivacy) this.setPrivacy('');
      return;
    }
    const request = this.privacyRequest;
    if (state === PrivacyState.PrvOffSucceeded && request?.on && this.confirmedPrivacy && impl === this.confirmedPrivacy) {
      this.setPrivacy(''); // Changing implementations may turn the old one off first.
      return;
    }
    if (!request || (request.impl && impl && request.impl !== impl)) return;
    const on = state === PrivacyState.PrvOnSucceeded || state === PrivacyState.PrvOnFailedDenied ||
      state === PrivacyState.PrvOnFailedPlugin || state === PrivacyState.PrvOnFailed;
    const off = state === PrivacyState.PrvOffSucceeded || state === PrivacyState.PrvOffFailed;
    if ((state !== PrivacyState.PrvNotSupported && !(request.on ? on : off)) ||
      (request.on && (!this.keyboard || !this.io.permission('privacy_mode')))) return;
    this.privacyRequest = undefined;
    switch (state) {
      case PrivacyState.PrvOnSucceeded: this.setPrivacy(impl || request.impl || legacyPrivacy); return;
      case PrivacyState.PrvOffSucceeded: this.setPrivacy(''); return;
      case PrivacyState.PrvNotSupported: this.msgbox('custom-error', 'Privacy mode', details || 'Unsupported'); return;
      case PrivacyState.PrvOnFailedDenied: this.msgbox('custom-error', 'Privacy mode', 'Peer denied'); return;
      case PrivacyState.PrvOffFailed: this.msgbox('custom-error', 'Privacy mode', details || 'Failed to turn off'); return;
      default: this.msgbox('custom-error', 'Privacy mode', details || 'Failed');
    }
  }

  private receiveBlock(state: BlockState, details: string): void {
    if (!this.windows || !this.keyboard || !this.io.permission('block_input') || this.blockRequest === undefined) return;
    const on = state === BlockState.BlkOnSucceeded || state === BlockState.BlkOnFailed;
    const off = state === BlockState.BlkOffSucceeded || state === BlockState.BlkOffFailed;
    if (!(this.blockRequest ? on : off)) return;
    this.blockRequest = undefined;
    if (state === BlockState.BlkOnSucceeded || state === BlockState.BlkOffSucceeded) {
      this.io.event('update_block_input_state', { input_state: on ? 'on' : 'off' });
    } else {
      this.msgbox('custom-error', on ? 'Block user input' : 'Unblock user input', details || 'Failed');
    }
  }

  private setPrivacy(impl: string): void {
    this.confirmedPrivacy = impl;
    this.io.event('update_privacy_mode', { impl_key: impl });
  }

  private elevationNotice(tag: string, show: boolean, text: string): void {
    if (!show) this.io.event('cancel_msgbox', { tag });
    else if (this.peer?.sas_enabled === false && this.portableServiceRunning !== true) this.msgbox(tag, 'Prompt', text);
  }

  private dismissElevation(): void {
    for (const tag of ['request-elevation', 'wait-uac', 'on-uac', 'on-foreground-elevated', 'elevation-error']) {
      this.io.event('cancel_msgbox', { tag });
    }
  }

  private msgbox(type: string, title: string, text: string): void {
    this.io.event('msgbox', { type, title, text, link: '', hasRetry: false, allowLinks: false });
  }

  private boolOption(on: boolean): OptionMessage_BoolOption {
    return on ? OptionMessage_BoolOption.Yes : OptionMessage_BoolOption.No;
  }

  private send(command: MiscCommand): void {
    this.io.send({ $case: 'misc', value: { union: command } });
  }
}
