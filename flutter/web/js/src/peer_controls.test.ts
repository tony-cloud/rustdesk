import { BrowserPeerControls } from './peer_controls';
import {
  BackNotification_BlockInputState as BlockState,
  BackNotification_PrivacyModeState as PrivacyState, ControlKey, KeyboardMode, Message, OptionMessage_BoolOption,
  PeerInfo, SwitchDisplay, type Misc,
} from './generated/message';
import { ConnType } from './generated/rendezvous';

const mag = 'privacy_mode_impl_mag';
const mode2 = 'privacy_mode_impl_virtual_display';
const sizes = [{ width: 1920, height: 1080 }, { width: 1280, height: 720 }];
const displays = [{ name: 'A', width: 1920, height: 1080 }, { name: 'B', width: 1280, height: 720 }];

function fixture({ mode = ConnType.DEFAULT_CONN, platform = 'Windows', version = '1.5.3', installed = true,
  idd = 'rustdesk_idd' } = {}) {
  const sent: NonNullable<Message['union']>[] = [];
  const events: Record<string, unknown>[] = [];
  const permissions = new Map<string, boolean>();
  let active = false;
  let lockAfterSession = '';
  const controls = new BrowserPeerControls(mode, {
    active: () => active,
    permission: (name) => permissions.get(name) !== false,
    option: (name) => name === 'lock-after-session-end' ? lockAfterSession : '',
    send: (command) => {
      const packet = Message.decode(Message.encode({ union: command }).finish()).union;
      if (packet) sent.push(packet);
    },
    event: (name, data) => events.push({ name, ...data }),
    closeForPrivacy: () => { active = false; },
  });
  const info = PeerInfo.fromPartial({ platform, version, displays, features: { privacy_mode: true },
    resolutions: { resolutions: sizes }, windows_sessions: { sessions: [{ sid: 4294967295, name: 'Console' }] },
    platform_additions: JSON.stringify({ is_installed: installed, idd_impl: idd,
      rustdesk_virtual_displays: [2], supported_privacy_mode_impl: [[mag, 'Privacy'], [mode2, 'Mode 2']] }),
  });
  const receive = (command: NonNullable<Misc['union']>) => {
    const packet = Message.decode(Message.encode({ union: { $case: 'misc', value: { union: command } } }).finish()).union;
    if (packet?.$case === 'misc' && packet.value.union) controls.receive(packet.value.union);
  };
  return { controls, sent, events, receive, info,
    misc: () => sent.flatMap((packet) => packet.$case === 'misc' ? [packet.value.union] : []),
    authenticate: () => { active = true; controls.initialize(info); },
    retire: () => { active = false; controls.retire(); },
    lock: () => { lockAfterSession = 'Y'; },
    revoke: (name: string) => { permissions.set(name, false); controls.permissionChanged(); },
  };
}

describe('Web peer controls', () => {
  it('encodes the advertised resolution and offered Windows SID on the applicable display wire path', () => {
    const modern = fixture({ version: '1.2.4' });
    modern.controls.changeResolution(0, 1920, 1080);
    modern.authenticate();
    modern.controls.offerWindowsSessions();
    expect(modern.events).toContainEqual({ name: 'set_multiple_windows_session', windows_sessions: [{ sid: '4294967295', name: 'Console' }] });
    modern.controls.selectWindowsSession('4294967296');
    modern.controls.selectWindowsSession('42');
    modern.controls.selectWindowsSession('4294967295');
    modern.controls.selectWindowsSession('4294967295');
    modern.controls.changeResolution(0, 1921, 1080);
    modern.controls.changeResolution(1, 1920, 1080);
    modern.controls.syncDisplay(SwitchDisplay.fromPartial({ display: 1, resolutions: { resolutions: sizes } }));
    modern.controls.changeResolution(1, 1280, 720);
    expect(modern.misc()).toEqual([
      { $case: 'selected_sid', value: 4294967295 },
      { $case: 'change_display_resolution', value: { display: 1, resolution: sizes[1] } },
    ]);

    const legacy = fixture({ version: '1.2.3' });
    legacy.authenticate();
    legacy.controls.syncDisplay(SwitchDisplay.fromPartial({ display: 1, resolutions: { resolutions: sizes } }));
    legacy.controls.changeResolution(0, 1280, 720);
    legacy.controls.changeResolution(1, 1280, 720);
    expect(legacy.misc()).toEqual([{ $case: 'change_resolution', value: sizes[1] }]);
  });

  it('allows only advertised Linux privacy mode across displays', () => {
    const linux = 'privacy_mode_impl_linux';
    const peer = fixture({ platform: 'Linux' });
    peer.authenticate();
    peer.controls.togglePrivacy(mag, true);
    peer.controls.togglePrivacy(linux, true);
    expect(peer.misc()).toEqual([]);

    peer.controls.syncPeer(PeerInfo.fromPartial({ displays,
      platform_additions: JSON.stringify({ supported_privacy_mode_impl: [[linux, 'Privacy']] }) }));
    peer.controls.selectDisplays([0, 1]);
    peer.controls.togglePrivacy(linux, true);
    expect(peer.misc()).toEqual([{ $case: 'toggle_privacy_mode', value: { impl_key: linux, on: true } }]);
  });

  it('requires matching privacy feedback and uses the advertised IDD state', () => {
    const peer = fixture();
    peer.authenticate();
    const privacy = (value: PrivacyState, impl_key = mag) => peer.receive({ $case: 'back_notification',
      value: { union: { $case: 'privacy_mode_state', value }, details: '', impl_key } });
    peer.controls.togglePrivacy('unadvertised', true);
    peer.controls.togglePrivacy(mag, true);
    peer.controls.toggleVirtualDisplay(3, true);
    privacy(PrivacyState.PrvOnSucceeded, mode2);
    expect(peer.controls.privacyImplementation).toBe('');
    privacy(PrivacyState.PrvOnFailedDenied);
    expect(peer.events).toContainEqual(expect.objectContaining({ name: 'msgbox', text: 'Peer denied' }));
    peer.controls.togglePrivacy(mag, true);
    privacy(PrivacyState.PrvOnSucceeded);
    expect(peer.controls.privacyImplementation).toBe(mag);
    peer.controls.toggleVirtualDisplay(-1, false);
    privacy(PrivacyState.PrvOffByPeer);
    peer.controls.toggleVirtualDisplay(0, true);
    peer.controls.toggleVirtualDisplay(2, true);
    peer.controls.toggleVirtualDisplay(2, false);
    peer.controls.toggleVirtualDisplay(-1, false);
    peer.controls.togglePrivacy(mag, true);
    peer.revoke('privacy_mode');
    privacy(PrivacyState.PrvOnSucceeded);
    expect(peer.controls.privacyImplementation).toBe('');
    expect(peer.misc()).toEqual([
      { $case: 'toggle_privacy_mode', value: { impl_key: mag, on: true } },
      { $case: 'toggle_privacy_mode', value: { impl_key: mag, on: true } },
      { $case: 'toggle_virtual_display', value: { display: 2, on: false } },
      { $case: 'toggle_virtual_display', value: { display: -1, on: false } },
      { $case: 'toggle_privacy_mode', value: { impl_key: mag, on: true } },
    ]);

    const legacy = fixture({ version: '1.2.3' });
    legacy.authenticate();
    legacy.controls.togglePrivacy(mag, true);
    expect(legacy.misc()).toEqual([{ $case: 'option', value: expect.objectContaining({ privacy_mode: OptionMessage_BoolOption.Yes }) }]);

    const amyuni = fixture({ idd: 'amyuni_idd' });
    amyuni.authenticate();
    amyuni.controls.toggleVirtualDisplay(0, false);
    amyuni.controls.toggleVirtualDisplay(0, true);
    expect(amyuni.misc()).toEqual([{ $case: 'toggle_virtual_display', value: { display: 0, on: true } }]);
  });

  it('reports block-input as unknown until evidence and elevation success only after portable service starts', () => {
    const peer = fixture({ installed: false });
    peer.authenticate();
    peer.controls.blockLocalInput(true);
    peer.controls.blockLocalInput(false);
    const block = (value: BlockState) => peer.receive({ $case: 'back_notification',
      value: { union: { $case: 'block_input_state', value }, details: 'No permission', impl_key: '' } });
    block(BlockState.BlkOnFailed);
    block(BlockState.BlkOffFailed);
    expect(peer.events).toEqual([
      { name: 'update_block_input_state', input_state: 'unknown' },
      { name: 'update_block_input_state', input_state: 'unknown' },
      expect.objectContaining({ name: 'msgbox', title: 'Unblock user input', text: 'No permission' }),
    ]);
    peer.receive({ $case: 'elevation_response', value: '' });
    expect(peer.events).not.toContainEqual(expect.objectContaining({ type: 'wait-uac' }));
    peer.controls.elevate();
    const refusal = 'Peer denied https://peer.invalid/refusal';
    peer.receive({ $case: 'elevation_response', value: refusal });
    expect(peer.events).toContainEqual(expect.objectContaining({ type: 'elevation-error', text: refusal, link: '', allowLinks: false }));
    peer.controls.elevate({ username: 'administrator', password: 'example' });
    peer.receive({ $case: 'elevation_response', value: '' });
    expect(peer.events).toContainEqual(expect.objectContaining({ type: 'wait-uac' }));
    expect(peer.events).not.toContainEqual(expect.objectContaining({ text: 'Elevate successfully' }));
    peer.receive({ $case: 'portable_service_running', value: true });
    peer.controls.elevate();
    expect(peer.events).toContainEqual(expect.objectContaining({ name: 'portable_service_running', running: true }));
    expect(peer.misc()).toEqual([
      { $case: 'option', value: expect.objectContaining({ block_input: OptionMessage_BoolOption.Yes }) },
      { $case: 'option', value: expect.objectContaining({ block_input: OptionMessage_BoolOption.No }) },
      { $case: 'elevation_request', value: { union: { $case: 'direct', value: true } } },
      { $case: 'elevation_request', value: { union: { $case: 'logon', value: { username: 'administrator', password: 'example' } } } },
    ]);
  });

  it('sends native wake and Legacy keys, requires explicit safe auto login, and drops delayed credentials on retirement', () => {
    jest.useFakeTimers();
    try {
      const peer = fixture();
      peer.authenticate();
      peer.controls.osPassword('example', true);
      expect(peer.sent).toEqual([]);
      peer.controls.osPassword('example');
      jest.advanceTimersByTime(1349);
      expect(peer.sent.map((msg) => msg.$case === 'mouse_event' && [msg.value.mask, msg.value.x, msg.value.y])).toEqual([
        [10, 0, 0], [0, 0, 0], [0, 3, 3], [9, 0, 0], [10, 0, 0],
      ]);
      jest.advanceTimersByTime(1);
      expect(peer.sent.slice(5)).toEqual([
        { $case: 'key_event', value: expect.objectContaining({ mode: KeyboardMode.Legacy, press: true, union: { $case: 'seq', value: 'example' } }) },
        { $case: 'key_event', value: expect.objectContaining({ mode: KeyboardMode.Legacy, press: true, union: { $case: 'control_key', value: ControlKey.Return } }) },
      ]);
      peer.lock();
      peer.controls.osPassword('automatic', true);
      jest.advanceTimersByTime(1350);
      expect(peer.sent.at(-1)).toEqual({ $case: 'os_login', value: { username: '', password: 'automatic' } });
      peer.controls.osPassword('permission-lost');
      peer.revoke('keyboard');
      jest.advanceTimersByTime(1350);
      expect(peer.sent.at(-1)?.$case).toBe('mouse_event');

      const retired = fixture();
      retired.authenticate();
      retired.controls.osPassword('retired');
      retired.retire();
      retired.receive({ $case: 'elevation_response', value: '' });
      jest.advanceTimersByTime(1350);
      expect(retired.sent).toHaveLength(1);
      expect(retired.events).toEqual([{ name: 'web_peer_controls_reset' }]);
    } finally {
      jest.useRealTimers();
    }
  });

  it.each([ConnType.VIEW_CAMERA, ConnType.TERMINAL])('does not send display controls from mode %s', (mode) => {
    const peer = fixture({ mode, installed: false });
    peer.authenticate();
    peer.controls.offerWindowsSessions();
    peer.controls.selectWindowsSession('4294967295');
    peer.controls.changeResolution(0, 1920, 1080);
    peer.controls.togglePrivacy(mag, true);
    peer.controls.toggleVirtualDisplay(1, true);
    peer.controls.blockLocalInput(true);
    peer.controls.elevate();
    peer.controls.osPassword('example');
    peer.receive({ $case: 'portable_service_running', value: true });
    expect(peer.sent).toEqual([]);
    expect(peer.events).toEqual([]);
  });
});
