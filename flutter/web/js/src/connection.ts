import { cryptoReady, sodium } from './crypto';
import { type ConnectionOptions, relayEndpoint, rendezvousEndpoint } from './endpoints';
import { FileRelaySocket, type FileRelayStream } from './file_relay_socket';
import { publicServerKey, version } from './generated/metadata';
import {
  DisplayInfo, Hash, ImageQuality, KvmStatus, LoginRequest, LoginResponse, Message, Misc, OptionMessage, OptionMessage_BoolOption, PeerInfo,
  PermissionInfo_Permission, SupportedDecoding, type SupportedEncoding, ViewCamera,
} from './generated/message';
import {
  ConnType, type IdPk, NatType, PunchHoleRequest, PunchHoleResponse_Failure, RendezvousMessage, RequestRelay,
} from './generated/rendezvous';
import { HardwareKvmGate, hardwareKvmInput, hardwareKvmRequest, kvmCommand } from './kvm';
import type { ManagedLogin } from './managed_login';
import { challengePassword, createSessionKey, passwordHashSize, rendezvousPublicKey, saltedPassword, verifyPeerId } from './peer_auth';
import { BrowserPeerControls, isAdministratorTerminal, isApprovalLogin } from './peer_controls';
import { BrowserSettings, text, webDeviceName } from './settings';
import { BinarySocket, SocketFailure } from './transport';
import { browserGrant, type BrowserGrant } from './trusted_devices';
import type { VideoQualitySample } from './video';
import type { WireCodec } from './video_formats';

const receiveTimeout = 35_000;
let nextAttempt = 0;

function newWireSessionId(): bigint {
  return BigInt(new DataView(crypto.getRandomValues(new Uint8Array(4)).buffer).getUint32(0)) + 1n;
}

class PeerClosed extends Error {}
class AdministratorLoginError extends Error {}

export interface SessionRequest {
  id: string;
  sessionId: string;
  password: string;
  sharedPassword: boolean;
  mode: ConnType;
  loginMethod: string;
}

interface SessionCallbacks {
  event: (name: string, content?: Record<string, unknown>) => void;
  media: (message: Message) => void;
  clear: () => void;
  inputAllowed: (allowed: boolean) => void;
  displayLayout: (displays: DisplayInfo[], initial?: number) => void;
  prepareMedia?: (signal: AbortSignal) => Promise<void>;
  videoSample?: (elapsedSeconds: number) => VideoQualitySample;
  fileRelayStream?: () => FileRelayStream | undefined;
  waitForDownloadCapacity?: () => Promise<void> | undefined;
  addressBookOwner?: () => string;
  managedLogin?: ManagedLogin;
  trustedDevice?: { origin: string; owner: string; current: () => boolean };
}

const permissionNames = new Map([
  [PermissionInfo_Permission.Keyboard, 'keyboard'], [PermissionInfo_Permission.Clipboard, 'clipboard'],
  [PermissionInfo_Permission.Audio, 'audio'], [PermissionInfo_Permission.File, 'file'],
  [PermissionInfo_Permission.Restart, 'restart'], [PermissionInfo_Permission.Recording, 'recording'],
  [PermissionInfo_Permission.BlockInput, 'block_input'], [PermissionInfo_Permission.PrivacyMode, 'privacy_mode'],
]);

const rendezvousFailures = new Map([
  [PunchHoleResponse_Failure.ID_NOT_EXIST, 'ID does not exist'],
  [PunchHoleResponse_Failure.OFFLINE, 'Remote desktop is offline'],
  [PunchHoleResponse_Failure.LICENSE_MISMATCH, 'Key mismatch'],
  [PunchHoleResponse_Failure.LICENSE_OVERUSE, 'Key overuse'],
]);

function displayEvent(display: DisplayInfo) {
  const { x, y, width, height, cursor_embedded, original_resolution, scale } = display;
  return {
    x, y, width, height, cursor_embedded: Number(cursor_embedded),
    original_width: original_resolution?.width, original_height: original_resolution?.height,
    scaled_width: scale > 0 ? Math.round(width / scale) : undefined,
  };
}

export class BrowserSession {
  private attempt?: AbortController;
  private round = 0;
  peerControls?: BrowserPeerControls;
  private socket?: BinarySocket | FileRelaySocket;
  private challenge?: Hash;
  private peer?: PeerInfo;
  private password?: Uint8Array;
  private preset: string;
  private wireSessionId = newWireSessionId();
  private codeOnly = false;
  private readonly permissions = new Map<string, boolean>();
  private authenticated = false;
  private administratorSubmitted = false;
  private grant?: BrowserGrant;
  private managedId?: string;
  private loginRound = 0;
  private advertisedTrust = false;
  private awaitingCode = false;
  private offeredTrust = false;
  private requestedTrust?: 'sent' | 'unavailable';
  private connected = false;
  private rememberPassword = false;
  private rememberAddressBookPassword = false;
  private readonly kvm?: HardwareKvmGate;
  private readonly kvmDisplayOptions = new Map<string, string>();
  private peerEncoding?: SupportedEncoding;
  private quality?: { since: number; bytes: number; timer: ReturnType<typeof setTimeout> };

  constructor(
    readonly request: SessionRequest,
    readonly options: ConnectionOptions,
    private settings: BrowserSettings,
    private callbacks: SessionCallbacks,
    private localPlatform: string,
    private readonly decoding: SupportedDecoding | (() => SupportedDecoding),
    private browserMedia: { audio: boolean; clipboard: boolean } = { audio: false, clipboard: false },
    private accountToken: (server: URL) => string = () => '',
  ) {
    const kvm = hardwareKvmRequest(request.loginMethod);
    if (kvm) {
      if (request.mode !== ConnType.VIEW_CAMERA) throw new Error('Invalid hardware KVM session type');
      this.kvm = new HardwareKvmGate(kvm.request_input);
    }
    this.preset = request.password;
    request.password = '';
    this.rememberPassword = Boolean(this.settings.getPeer(request.id)?.password);
  }

  get isHardwareKvm(): boolean { return this.kvm !== undefined; }
  get isAdministratorTerminal(): boolean {
    return this.request.mode === ConnType.TERMINAL && isAdministratorTerminal(this.request.loginMethod);
  }
  get terminalServiceOption(): string {
    return this.isAdministratorTerminal ? 'terminal-admin-service-id' : 'terminal-service-id';
  }
  get peerControlAttempt(): string { return this.attempt ? String(this.round) : ''; }
  get platform(): string { return this.peer?.platform ?? ''; }
  get verificationPrompt(): string { return this.awaitingCode ? `${this.round}/${this.loginRound}` : ''; }
  get canReconnectWithCode(): boolean { return this.awaitingCode && this.offeredTrust && !this.codeOnly; }
  get canTrustBrowser(): boolean {
    return this.awaitingCode && this.offeredTrust && this.callbacks.trustedDevice?.current() === true;
  }
  get persistentPassword(): boolean { return this.rememberPassword; }
  get sessionId(): string { return this.wireSessionId.toString(); }
  get status(): number { return this.connected ? 1 : 0; }
  get bufferedAmount(): number { return this.socket?.bufferedAmount ?? 0; }
  get canStreamDownload(): boolean | undefined {
    const socket = this.socket;
    if (!this.authenticated || !socket) return;
    if (!(socket instanceof FileRelaySocket)) return false;
    if (!socket.isOpen) return;
    // The Windows service can queue file blocks in the connection manager before the relay sees them.
    return this.platform === 'Linux' || this.platform === 'Mac OS' || this.platform === 'Android';
  }

  hasPermission(name: string): boolean {
    return this.authenticated && this.permissions.get(name) !== false;
  }

  peerSupportsCodec(codec: WireCodec): boolean {
    if (!this.authenticated || codec === 'vp9s') return true;
    const field = codec.slice(0, -1) as Exclude<keyof SupportedEncoding, 'i444'>;
    return this.peerEncoding?.[field] === true;
  }

  start(): void {
    if (this.attempt) return;
    this.settings.set('option:local:last_remote_id', this.request.id);
    const attempt = new AbortController();
    this.attempt = attempt;
    this.round = ++nextAttempt;
    if (this.request.mode === ConnType.DEFAULT_CONN || this.isAdministratorTerminal) {
      this.peerControls = new BrowserPeerControls(this.request.mode, {
        active: () => this.attempt === attempt && !attempt.signal.aborted && this.authenticated,
        permission: (name) => this.hasPermission(name),
        option: (name) => this.getOption(name),
        send: (command) => this.send(command),
        event: (name, content) => this.callbacks.event(name, content),
        closeForPrivacy: () => { throw new PeerClosed('Someone turns on privacy mode, exit'); },
      });
    }
    this.kvm?.begin();
    void this.run(attempt).catch((error: unknown) => {
      if (attempt.signal.aborted || this.attempt !== attempt) return;
      const retry = this.authenticated && error instanceof SocketFailure;
      this.reset();
      const title = error instanceof AdministratorLoginError ? 'Login Error' :
        error instanceof PeerClosed ? 'Connection closed' : 'Connection Error';
      this.msgbox('error', title, error instanceof Error ? error.message : String(error), retry,
        !this.isAdministratorTerminal);
    });
  }

  reconnect(): void {
    this.reset();
    this.start();
  }

  reconnectWithCode(prompt: string): void {
    if (!this.canReconnectWithCode || this.verificationPrompt !== prompt) return;
    this.codeOnly = true;
    const previous = this.wireSessionId;
    do { this.wireSessionId = newWireSessionId(); } while (this.wireSessionId === previous);
    this.reconnect();
  }

  close(): void {
    this.reset();
    this.password?.fill(0);
    this.password = undefined;
    this.preset = '';
  }

  private reset(): void {
    if (this.quality) clearTimeout(this.quality.timer);
    this.quality = undefined;
    this.peerEncoding = undefined;
    const peerControls = this.peerControls;
    this.peerControls = undefined;
    this.releaseHardwareKvm();
    const offline = this.kvm?.retire();
    if (offline) this.emitHardwareKvmStatus(offline);
    this.kvm?.clear();
    this.callbacks.clear();
    this.attempt?.abort();
    this.attempt = undefined;
    this.socket = undefined;
    this.challenge = undefined;
    this.grant = undefined;
    this.managedId = undefined;
    this.clearVerification();
    this.peer = undefined;
    this.connected = false;
    this.authenticated = false;
    this.administratorSubmitted = false;
    this.rememberAddressBookPassword = false;
    this.permissions.clear();
    peerControls?.retire();
  }

  private async run(attempt: AbortController): Promise<void> {
    await cryptoReady();
    attempt.signal.throwIfAborted();
    if (this.callbacks.prepareMedia) {
      await this.callbacks.prepareMedia(attempt.signal);
      attempt.signal.throwIfAborted();
    }
    const { id, mode } = this.request;
    const rootKey = rendezvousPublicKey(this.options.key || (this.options.rendezvous ? '' : publicServerKey));
    const address = rendezvousEndpoint(this.options);
    const rendezvous = new BinarySocket(address, attempt.signal);
    const reply = await (async () => {
      try {
        await rendezvous.ready;
        rendezvous.send(RendezvousMessage.encode({
          union: { $case: 'punch_hole_request', value: PunchHoleRequest.fromPartial({
            id, conn_type: mode, nat_type: NatType.SYMMETRIC, licence_key: this.options.key,
            version, force_relay: true, token: this.accountToken(address),
          }) },
        }).finish());
        let received = RendezvousMessage.decode(await rendezvous.read()).union;
        if (received?.$case === 'key_exchange') received = RendezvousMessage.decode(await rendezvous.read()).union;
        if (received?.$case === 'punch_hole_response') {
          const { failure, other_failure } = received.value;
          throw new Error(other_failure || rendezvousFailures.get(failure) || 'The server refused the connection');
        }
        if (received?.$case !== 'relay_response') throw new Error('The server did not give a relay address');
        if (received.value.refuse_reason) throw new Error(received.value.refuse_reason);
        if (!/^[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12}$/i.test(received.value.uuid) || received.value.union?.$case !== 'pk') {
          throw new Error('The rendezvous server did not provide a signed peer identity');
        }
        return received.value;
      } finally {
        rendezvous.close();
      }
    })();
    const peerIdentity = verifyPeerId(reply.union?.$case === 'pk' ? reply.union.value : new Uint8Array(), rootKey, id);
    attempt.signal.throwIfAborted();
    const relayUrl = relayEndpoint(this.options, address, reply.relay_server);
    const Stream = mode === ConnType.FILE_TRANSFER ? this.callbacks.fileRelayStream?.() : undefined;
    const relay = Stream ? new FileRelaySocket(relayUrl, attempt.signal, Stream) : new BinarySocket(relayUrl, attempt.signal);
    this.socket = relay;
    await relay.ready;
    relay.send(RendezvousMessage.encode({
      union: { $case: 'request_relay', value: RequestRelay.fromPartial({
        licence_key: this.options.key, id, uuid: reply.uuid, conn_type: mode,
      }) },
    }).finish());
    const hello = Message.decode(await relay.read()).union;
    if (hello?.$case !== 'signed_id') throw new Error('The remote computer did not send a signed handshake');
    const ephemeralKey = verifyPeerId(hello.value.id, peerIdentity.pk, id);
    const { response, cipher } = createSessionKey(ephemeralKey);
    try {
      relay.send(Message.encode({ union: { $case: 'public_key', value: response } }).finish());
    } catch (error) {
      cipher.close();
      throw error;
    }
    relay.setCipher(cipher);
    const partition = this.callbacks.trustedDevice;
    if (partition && !this.codeOnly) {
      const current = () => this.socket === relay && this.attempt === attempt && !attempt.signal.aborted && partition.current();
      const grant = await browserGrant(partition.origin, address.href, rootKey, peerIdentity.id, peerIdentity.pk,
        partition.owner, current);
      if (current()) this.grant = grant;
    }

    while (!attempt.signal.aborted) {
      if (relay instanceof FileRelaySocket) {
        const capacity = this.callbacks.waitForDownloadCapacity?.();
        if (capacity) await capacity;
        attempt.signal.throwIfAborted();
      }
      const bytes = await relay.read(receiveTimeout);
      attempt.signal.throwIfAborted();
      if (bytes.length === 0) continue;
      if (this.quality) this.quality.bytes += bytes.byteLength;
      const message = Message.decode(bytes);
      if (!this.connected) {
        this.connected = true;
        this.callbacks.event('connection_ready', { secure: true, direct: false, stream_type: 'WebSocket' });
      }
      this.receive(message, peerIdentity);
    }
  }

  login(payload: { password: string; osUsername: string; osPassword: string; remember: boolean }): void {
    if (!this.challenge || this.authenticated || this.managedId) return;
    if (this.isAdministratorTerminal && (!payload.osUsername.trim() ||
      (!isApprovalLogin(this.request.loginMethod) && !payload.password && !this.password))) return;
    if (payload.password && !isApprovalLogin(this.request.loginMethod)) {
      this.password?.fill(0);
      this.password = saltedPassword(payload.password, this.challenge.salt);
      this.rememberPassword = payload.remember;
      this.rememberAddressBookPassword = payload.remember;
    } else if (!this.isAdministratorTerminal) {
      this.password?.fill(0);
      this.password = undefined;
      this.rememberPassword = payload.remember;
      this.rememberAddressBookPassword = false;
    }
    this.sendLogin(payload.osUsername, payload.osPassword);
    if (this.isAdministratorTerminal) this.administratorSubmitted = true;
  }

  private clearVerification(): void {
    ++this.loginRound;
    this.awaitingCode = this.offeredTrust = this.advertisedTrust = false;
    this.requestedTrust = undefined;
  }

  private dispatchCredential(password: boolean, useGrant: boolean,
    send: (supported: boolean, token?: Uint8Array) => void): void {
    const socket = this.socket;
    const round = this.loginRound;
    const active = () => this.socket === socket && this.loginRound === round && !this.authenticated;
    const current = () => active() && this.callbacks.trustedDevice?.current() === true;
    if (!useGrant || !this.grant || !current()) {
      send(false);
      return;
    }
    let dispatched = false;
    void this.grant.withCredential(password, current, (supported, token) => {
      if (!active()) return;
      dispatched = true;
      send(supported, token);
    }).then(() => {
      if (!dispatched && active()) send(false);
    }).catch(() => {
      if (active()) socket?.close(new Error('The connection could not send a packet'));
    });
  }

  send2FA(code: string, trust = false): void {
    if (!this.awaitingCode || this.authenticated || !code.trim()) return;
    if (this.managedId && !this.callbacks.managedLogin?.current()) {
      this.socket?.close(new Error('The signed-in account changed. Reconnect to continue.'));
      return;
    }
    const requested = trust && this.offeredTrust;
    this.awaitingCode = false;
    this.dispatchCredential(false, requested, (supported) => {
      if (requested) this.requestedTrust = supported ? 'sent' : 'unavailable';
      this.send({ $case: 'auth_2fa', value: { code, trust_this_device: requested && supported, hwid: new Uint8Array() } }, true);
    });
  }

  setOption(name: string, value: string): void {
    if (this.kvm) {
      if (name === 'show-quality-monitor' || name === 'i444') this.kvmDisplayOptions.set(name, value);
      return;
    }
    if (['os-password', 'auto-login', 'privacy-mode', 'privacy-mode-impl-key'].includes(name)) return;
    this.settings.setPeer(this.request.id, { ...this.settings.getPeer(this.request.id), [name]: value });
    if (name === 'view-only' && value === 'Y') this.peerControls?.permissionChanged();
  }

  updateDecoding(): void {
    this.send({ $case: 'misc', value: { union: { $case: 'option', value: OptionMessage.fromPartial({ supported_decoding: this.decodingOffer() }) } } });
  }

  private decodingOffer(): SupportedDecoding {
    return typeof this.decoding === 'function' ? this.decoding() : this.decoding;
  }

  getOption(name: string): string {
    if (name === 'os-password' || name === 'auto-login') return '';
    if (name === 'privacy-mode') return this.peerControls?.privacyImplementation ? 'Y' : '';
    if (name === 'privacy-mode-impl-key') return this.peerControls?.privacyImplementation ?? '';
    return this.kvmDisplayOptions.get(name) ?? text(this.settings.getPeer(this.request.id)?.[name], this.settings.userDefault(name));
  }

  private startVideoQuality(): void {
    const attempt = this.attempt;
    const sample = this.callbacks.videoSample;
    if (!attempt || !sample || this.quality) return;
    const tick = () => {
      if (this.attempt !== attempt || !this.authenticated || this.quality !== quality) return;
      const now = performance.now();
      const elapsed = now - quality.since;
      if (elapsed < 1000) {
        quality.timer = setTimeout(tick, Math.ceil(1000 - elapsed));
        return;
      }
      const seconds = elapsed / 1000;
      const speed = `${(quality.bytes / 1024 / seconds).toFixed(2)}kB/s`;
      quality.since = now;
      quality.bytes = 0;
      quality.timer = setTimeout(tick, 1000);
      this.callbacks.event('update_quality_status', { speed, ...sample(seconds) });
    };
    const quality = { since: performance.now(), bytes: 0, timer: setTimeout(tick, 1000) };
    this.quality = quality;
  }

  hardwareKvmFrameDecoded(): void {
    this.kvm?.frameDecoded();
  }

  hardwareKvmGeometryMismatch(): void {
    if (!this.kvm?.mayRender()) return;
    this.releaseHardwareKvm();
    this.socket?.close(new PeerClosed('Hardware KVM capture changed size. Reconnect to the target.'));
  }

  hardwareKvmInput(payload: Record<string, unknown>, windowFocused: boolean): void {
    const kvm = this.kvm;
    if (!kvm || !this.authenticated || payload.round !== kvm.round) return;
    if (payload.hardware_kvm === 'frame_ready') {
      kvm.firstFramePresented(payload.round, payload.receipt);
      return;
    }
    if (!windowFocused && payload.hardware_kvm !== 'release_all') return;
    const input = hardwareKvmInput(payload);
    if (input) this.send({ $case: 'hardware_kvm_input', value: input });
  }

  releaseHardwareKvm(): void {
    if (this.kvm?.allowsInput()) this.send({ $case: 'hardware_kvm_input', value: { union: { $case: 'release_all', value: true } } });
  }

  send(command: NonNullable<Message['union']>, beforeLogin = false): void {
    const socket = this.socket;
    if (!socket || (!beforeLogin && !this.authenticated)) return;
    const authorized = !beforeLogin && this.kvm ? kvmCommand(command, this.kvm) : command;
    if (!authorized) return;
    try {
      socket.send(Message.encode({ union: authorized }).finish());
    } catch (error) {
      if (beforeLogin) throw error;
      socket.close(error instanceof Error ? error : new Error('The connection could not send a packet'));
    }
  }

  private msgbox(type: string, title: string, text = '', hasRetry = false, allowLinks = true): void {
    this.callbacks.event('msgbox', { type, title, text, link: '', hasRetry, ...(allowLinks ? {} : { allowLinks: false }) });
  }

  private receive(message: Message, peerIdentity: IdPk): void {
    const command = message.union;
    switch (command?.$case) {
      case 'hash':
        this.receiveChallenge(command.value, peerIdentity);
        break;
      case 'test_delay':
        if (!command.value.from_client) {
          this.send(command, true);
          this.callbacks.event('update_quality_status', {
            delay: command.value.last_delay,
            target_bitrate: command.value.target_bitrate,
            ...(command.value.hw_encode === 1
              ? { codec_hw_encode: 'false' }
              : command.value.hw_encode === 2
                ? { codec_hw_encode: 'true' }
                : {}),
          });
        }
        break;
      case 'login_response':
        try {
          this.receiveLoginResponse(command.value);
        } finally {
          command.value.trusted_device_v2_token.fill(0);
        }
        break;
      case 'hardware_kvm_status':
        if (this.authenticated && this.kvm) this.receiveHardwareKvmStatus(command.value);
        break;
      case 'video_frame':
        if (this.authenticated && (!this.kvm || (command.value.display === 0 && this.kvm.mayRender()))) this.callbacks.media(message);
        break;
      case 'peer_info':
        if (this.authenticated && !this.kvm) {
          if (command.value.encoding) this.peerEncoding = command.value.encoding;
          this.peerControls?.syncPeer(command.value);
          this.callbacks.displayLayout(command.value.displays);
          this.callbacks.event('sync_peer_info', { displays: command.value.displays.map(displayEvent) });
          if (command.value.platform_additions || this.peerControls) {
            this.callbacks.event('sync_platform_additions', { platform_additions: command.value.platform_additions });
          }
        }
        break;
      case 'message_box': this.peerControls?.receiveMessageBox(command.value); break;
      case 'misc': this.receiveMisc(command.value); break;
      default:
        if (this.authenticated && !this.kvm) this.callbacks.media(message);
    }
  }

  private receiveHardwareKvmStatus(status: KvmStatus, initial = false): void {
    const kvm = this.kvm;
    const display = this.peer?.displays[0];
    if (!kvm || !display || (!initial && !kvm.mayRender())) return;
    kvm.update(status);
    if (initial) {
      if (!kvm.mayRender()) throw new PeerClosed('Hardware KVM capture is unavailable');
      this.callbacks.displayLayout([display], 0);
    } else if (!kvm.mayRender()) {
      this.callbacks.displayLayout([]);
    }
    this.emitHardwareKvmStatus(status, initial ? display : undefined);
  }

  private emitHardwareKvmStatus(status: KvmStatus, display?: DisplayInfo): void {
    this.callbacks.event('hardware_kvm_status', {
      version: status.version, target: status.target, capture: status.capture, input: status.input, round: this.kvm?.round,
      ...(display ? { width: display.width, height: display.height } : {}),
    });
  }

  private receiveChallenge(challenge: Hash, peerIdentity: IdPk): void {
    if (this.authenticated) return;
    if (this.managedId) throw new Error('The host changed the login challenge');
    if (this.challenge && this.isAdministratorTerminal) return;
    const initial = !this.challenge;
    this.clearVerification();
    this.challenge = challenge;
    const approval = isApprovalLogin(this.request.loginMethod);
    if (!approval && this.preset) {
      this.password = saltedPassword(this.preset, challenge.salt);
      this.preset = '';
    }
    if (!this.password && !approval && this.rememberPassword) {
      const stored = this.settings.getPeer(this.request.id);
      if (stored?.password_salt === challenge.salt && typeof stored.password === 'string') {
        try {
          const password = sodium.from_base64(stored.password, sodium.base64_variants.ORIGINAL);
          if (password.length === passwordHashSize) this.password = password;
        } catch {
          this.rememberPassword = false;
        }
      }
    }
    if (this.isAdministratorTerminal) {
      this.promptAdministratorLogin();
      return;
    }
    if (approval) this.msgbox('wait-remote-accept-nook', 'Prompt', 'Please wait for the remote side to accept your session request...');
    else if (initial && !this.password && !this.codeOnly && this.callbacks.managedLogin && challenge.challenge.startsWith('TC2.')) {
      this.sendLogin('', '', peerIdentity);
      return;
    } else if (!this.password) this.msgbox('input-password', 'Password Required');
    this.sendLogin();
  }

  changeImageQuality(value: string): void {
    if (!['low', 'balanced', 'best', 'custom'].includes(value)) return;
    this.setOption('image_quality', value);
    this.send({ $case: 'misc', value: { union: {
      $case: 'option', value: OptionMessage.fromPartial(this.imageQuality()),
    } } });
  }

  private imageQuality(): Partial<OptionMessage> {
    switch (this.getOption('image_quality')) {
      case 'low': return { image_quality: ImageQuality.Low };
      case 'best': return { image_quality: ImageQuality.Best };
      case 'custom': {
        const quality = Number(this.getOption('custom_image_quality'));
        const fps = Number(this.getOption('custom-fps'));
        const maxQuality = this.options.rendezvous ? 4096 : 100;
        const maxFps = this.options.rendezvous ? 240 : 30;
        return {
          custom_image_quality: Math.min(Number.isInteger(quality) && quality > 0 ? quality : 50, maxQuality) << 8,
          custom_fps: Math.min(Number.isInteger(fps) && fps > 0 ? fps : 30, maxFps),
        };
      }
      default: return { image_quality: ImageQuality.Balanced };
    }
  }

  private sendLogin(osUsername = '', osPassword = '', peerIdentity?: IdPk): void {
    if (!this.challenge) return;
    this.clearVerification();
    const usePassword = !isApprovalLogin(this.request.loginMethod) && this.password;
    const password = usePassword ? challengePassword(usePassword, this.challenge.challenge) : new Uint8Array();
    const login = LoginRequest.fromPartial({
      username: this.request.id, my_id: 'web', my_name: webDeviceName(), my_platform: this.localPlatform,
      password, version, session_id: this.wireSessionId,
      option: OptionMessage.fromPartial({
        ...(this.request.mode === ConnType.DEFAULT_CONN || this.request.mode === ConnType.VIEW_CAMERA ? {
          ...this.imageQuality(), supported_decoding: this.decodingOffer(),
        } : {}),
        ...(this.kvm ? {} : {
          disable_audio: this.browserMedia.audio && this.getOption('disable-audio') !== 'Y' ? OptionMessage_BoolOption.No : OptionMessage_BoolOption.Yes,
          disable_clipboard: this.browserMedia.clipboard && this.getOption('view-only') !== 'Y' && this.getOption('disable-clipboard') !== 'Y'
            ? OptionMessage_BoolOption.No : OptionMessage_BoolOption.Yes,
          lock_after_session_end: this.request.mode === ConnType.DEFAULT_CONN &&
            this.getOption('view-only') !== 'Y' && this.getOption('lock-after-session-end') === 'Y'
            ? OptionMessage_BoolOption.Yes : OptionMessage_BoolOption.NotSet,
          terminal_persistent: this.getOption('terminal-persistent') === 'Y' ? OptionMessage_BoolOption.Yes : OptionMessage_BoolOption.NotSet,
        }),
      }),
    });
    switch (this.request.mode) {
      case ConnType.FILE_TRANSFER:
        login.union = { $case: 'file_transfer', value: { dir: '', show_hidden: false } };
        break;
      case ConnType.VIEW_CAMERA: {
        login.union = { $case: 'view_camera', value: ViewCamera.fromPartial({ hardware_kvm: hardwareKvmRequest(this.request.loginMethod) }) };
        break;
      }
      case ConnType.TERMINAL:
        login.union = { $case: 'terminal', value: { service_id: this.getOption(this.terminalServiceOption) } };
        login.os_login = this.isAdministratorTerminal ? { username: osUsername.trim(), password: osPassword }
          : { username: '', password: '' };
        break;
    }
    if (peerIdentity && this.callbacks.managedLogin) {
      const account = this.callbacks.managedLogin;
      const round = this.loginRound;
      const socket = this.socket;
      void account.prepare(this.challenge.challenge, peerIdentity, login).catch(() => undefined).then((managed) => {
        if (this.socket !== socket || this.loginRound !== round || this.authenticated) return;
        if (!managed || !account.current()) {
          this.msgbox('input-password', 'Password Required');
          if (this.loginRound === round) this.sendLogin();
          return;
        }
        this.managedId = managed.managementId;
        login.remember_v2 = managed.request;
        this.send({ $case: 'login_request', value: login }, true);
      }).catch(() => socket?.close(new Error('The connection could not send a packet')));
      return;
    }
    this.dispatchCredential(password.length > 0, true, (supported, token) => {
      this.advertisedTrust = login.trusted_device_v2_supported = supported;
      if (token) login.trusted_device_v2_token = token;
      try {
        this.send({ $case: 'login_request', value: login }, true);
      } finally {
        password.fill(0);
      }
    });
  }

  private promptAdministratorLogin(): void {
    const type = isApprovalLogin(this.request.loginMethod) ? 'terminal-admin-login-request-approval'
      : this.password ? 'terminal-admin-login' : 'terminal-admin-login-password';
    this.msgbox(type, '');
  }

  private receiveLoginResponse(response: LoginResponse): void {
    if (this.authenticated && (this.kvm || this.peerControls)) return;
    if (this.isAdministratorTerminal && !this.administratorSubmitted) return;
    const result = response.union;
    if (this.managedId) {
      const account = this.callbacks.managedLogin;
      if (!account?.current()) throw new Error('The signed-in account changed. Reconnect to continue.');
      if (result?.$case === 'peer_info') {
        if (!account.confirmed(response.remember_v2, this.managedId)) throw new Error('The host did not confirm managed access');
        this.managedId = undefined;
      } else if (result?.$case === 'error' && result.value === 'Remembered connection denied. Enter the host password again.') {
        // The host closes this connection on denial. Reconnect without asking for another grant.
        this.callbacks.managedLogin = undefined;
        const previous = this.wireSessionId;
        do { this.wireSessionId = newWireSessionId(); } while (this.wireSessionId === previous);
        this.reconnect();
        return;
      } else if (result?.$case === 'error' && !['2FA Required', 'Wrong 2FA Code', 'No Password Access'].includes(result.value)) {
        throw new Error(result.value || 'The host denied managed access');
      }
    }
    const advertised = this.advertisedTrust;
    const requested = !this.authenticated && this.requestedTrust;
    if (!this.authenticated) this.clearVerification();
    if (result?.$case === 'error') {
      switch (result.value) {
        case 'Empty Password':
        case 'Wrong Password':
          this.password?.fill(0);
          this.password = undefined;
          if (this.isAdministratorTerminal) {
            this.administratorSubmitted = false;
            this.promptAdministratorLogin();
            return;
          }
          this.msgbox(result.value === 'Empty Password' ? 'input-password' : 're-input-password', result.value,
            result.value === 'Wrong Password' ? 'Do you want to enter again?' : '');
          return;
        case '2FA Required':
        case 'Wrong 2FA Code':
          this.awaitingCode = true;
          this.advertisedTrust = advertised;
          this.offeredTrust = advertised && response.trusted_device_v2_supported;
          this.msgbox('input-2fa', result.value);
          return;
        case 'No Password Access':
          this.msgbox('wait-remote-accept-nook', 'Prompt', 'Please wait for the remote side to accept your session request...');
          return;
        default: {
          const reason = result.value || 'The remote computer refused login';
          if (this.isAdministratorTerminal) throw new AdministratorLoginError(reason);
          throw new Error(reason);
        }
      }
    }
    if (result?.$case !== 'peer_info') return;
    const info = result.value;
    if (this.isAdministratorTerminal && (info.platform !== 'Windows' || !info.features?.terminal)) {
      throw new AdministratorLoginError('Remote terminal is not supported by the remote side');
    }
    if (this.kvm) {
      if (!info.hardware_kvm || info.displays.length !== 1 || info.current_display !== 0 ||
        info.displays[0].width <= 0 || info.displays[0].height <= 0) {
        throw new PeerClosed('The remote computer did not confirm the requested hardware KVM session');
      }
    }
    this.peer = info;
    this.peerEncoding = info.encoding;
    const repeatLogin = this.authenticated;
    this.authenticated = true;
    this.startVideoQuality();
    if (this.kvm && info.hardware_kvm) {
      this.receiveHardwareKvmStatus(info.hardware_kvm, true);
      if (requested) this.rememberBrowser(response, requested === 'sent');
      return;
    }
    this.peerControls?.initialize(info);
    this.callbacks.displayLayout(info.displays, info.current_display);
    const owner = this.callbacks.addressBookOwner?.() ?? '';
    const stored = { ...this.settings.getPeer(this.request.id), info, tm: Date.now() } as Record<string, unknown>;
    if (!isApprovalLogin(this.request.loginMethod) && this.password && this.challenge && !this.request.sharedPassword) {
      if (this.rememberPassword) {
        const hash = sodium.to_base64(this.password, sodium.base64_variants.ORIGINAL);
        if (owner && this.rememberAddressBookPassword) {
          stored.addressBookPasswordOwner = owner;
        } else if (stored.password !== hash || stored.password_salt !== this.challenge.salt) {
          delete stored.addressBookPasswordOwner;
        }
        stored.password = hash;
        stored.password_salt = this.challenge.salt;
      } else {
        delete stored.password;
        delete stored.password_salt;
        delete stored.addressBookPasswordOwner;
      }
    }
    this.settings.storeRecentPeer(this.request.id, stored, owner);
    const { displays, features, resolutions, ...peerInfo } = info;
    this.callbacks.event('peer_info', {
      ...peerInfo, displays: displays.map(displayEvent), features: features ?? {}, resolutions: resolutions?.resolutions ?? [],
      ...(repeatLogin && { repeat_login: true }),
    });
    this.callbacks.inputAllowed(this.hasPermission('keyboard'));
    this.peerControls?.offerWindowsSessions();
    if (requested) this.rememberBrowser(response, requested === 'sent');
  }

  private rememberBrowser(response: LoginResponse, sentConsent: boolean): void {
    const socket = this.socket;
    const grant = this.grant;
    const round = this.loginRound;
    const active = () => this.socket === socket && this.authenticated && this.grant === grant && this.loginRound === round;
    const current = () => active() && this.callbacks.trustedDevice?.current() === true;
    const token = response.trusted_device_v2_token;
    const terminalSupported = this.request.mode !== ConnType.TERMINAL || this.peer?.features?.terminal;
    const saved = sentConsent && response.trusted_device_v2_supported && terminalSupported && token.length === 32 && grant && current()
      ? grant.save(token, current) : Promise.resolve(false);
    void saved.then((ok) => {
      if (!ok && active()) this.callbacks.event('toast', { type: 'error', text: 'Connected, but this browser could not be remembered.' });
    });
  }

  private receiveMisc(misc: Misc): void {
    const update = misc.union;
    if (update?.$case === 'supported_encoding') {
      if (this.authenticated) this.peerEncoding = update.value;
      return;
    }
    if (this.kvm && update?.$case !== 'close_reason') return;
    switch (update?.$case) {
      case 'permission_info': {
        const key = permissionNames.get(update.value.permission);
        if (key) {
          this.permissions.set(key, update.value.enabled);
          if (!update.value.enabled && ['keyboard', 'block_input', 'privacy_mode'].includes(key)) {
            this.peerControls?.permissionChanged();
          }
          if (key === 'keyboard') this.callbacks.inputAllowed(this.hasPermission('keyboard'));
          this.callbacks.event('permission', { [key]: update.value.enabled });
        }
        break;
      }
      case 'close_reason': throw new PeerClosed(update.value || 'The remote side closed the connection');
      case 'switch_display':
        if (this.authenticated) {
          this.peerControls?.syncDisplay(update.value);
          const { original_resolution, cursor_embedded, resolutions, ...display } = update.value;
          this.callbacks.event('switch_display', {
            ...display, cursor_embedded: Number(cursor_embedded),
            original_width: original_resolution?.width, original_height: original_resolution?.height,
            resolutions: resolutions?.resolutions ?? [],
          });
        }
        break;
      case 'chat_message':
        if (this.authenticated) this.callbacks.event('chat_client_mode', { text: update.value.text });
        break;
      case 'back_notification':
      case 'elevation_response':
      case 'portable_service_running':
      case 'uac':
      case 'foreground_window_elevated':
        this.peerControls?.receive(update);
        break;
      default:
        if (this.authenticated) this.callbacks.media({ union: { $case: 'misc', value: misc } });
    }
  }
}
