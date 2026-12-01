import { BrowserClipboard } from './clipboard';
import { ControlKey, KeyboardMode, Message } from './generated/message';
import { BrowserInput, defaultKeyboardSource, flutterKeyboardSource } from './input';

class TextInput extends EventTarget {
  tagName = 'TEXTAREA';
  style = {};
  value = '';
  constructor(private onFocus: (target: TextInput | null) => void) { super(); }
  setAttribute(): void {}
  closest(): null { return null; }
  focus(): void { this.onFocus(this); }
  remove(): void { this.onFocus(null); }
}

function fixture(platform = 'Linux', version = '1.5.3', additions: unknown = {}, localPasteUsesMeta = false) {
  let activeElement: TextInput | null = null;
  let ownsClipboard = false;
  const document = Object.assign(new EventTarget(), {
    getActiveElement: () => activeElement,
    hidden: false,
    hasFocus: () => true,
    body: { append: () => {} },
    querySelector: () => null,
    createElement: () => new TextInput((target) => { activeElement = target; }),
  });
  Object.defineProperty(document, 'activeElement', { get: document.getActiveElement });
  const browser = Object.assign(new EventTarget(), { document });
  const sent: Message['union'][] = [];
  const options = new Set<string>();
  const input = new BrowserInput(browser as unknown as Window, (packet) => {
    sent.push(Message.decode(Message.encode({ union: packet }).finish()).union);
  }, () => false, (metaPressed) => ownsClipboard && metaPressed === localPasteUsesMeta, (name) => options.has(name));
  input.setPeer(platform, version, additions, '');
  input.allow(true);
  input.enter(true);

  const key = (type: 'keydown' | 'keyup', code: string, name: string, options: Partial<KeyboardEvent> = {}) => {
    const event = Object.assign(new Event(type, { cancelable: true }), {
      code, key: name, altKey: false, ctrlKey: false, shiftKey: false, metaKey: false,
      getModifierState: () => false, ...options,
    });
    browser.dispatchEvent(event);
    return event;
  };
  return {
    input, sent, key, browser, document, options,
    enableClipboard: () => { ownsClipboard = true; },
    textInput: () => activeElement,
    focusLocalText: () => {
      activeElement?.dispatchEvent(new Event('blur'));
      activeElement = document.createElement();
    },
  };
}

function physical(mode: KeyboardMode, code: number, down: boolean, modifiers: ControlKey[] = []) {
  return { $case: 'key_event', value: {
    mode, down, press: false, modifiers, union: { $case: 'chr', value: code },
  } };
}

function mouse(mask: number, x = 0, y = 0, modifiers: ControlKey[] = []) {
  return { $case: 'mouse_event', value: { mask, x, y, modifiers } };
}

test('Reverse scroll applies to wheel and trackpad deltas and preserves absolute pointer movement', () => {
  const { input, options, sent } = fixture();
  try {
    const send = (type: string) => input.mouse({ type, x: '76', y: '-45' });
    send('wheel');
    send('trackpad');
    options.add('reverse_mouse_wheel');
    send('wheel');
    send('trackpad');
    input.mouse({ type: '', x: '76', y: '45' });
    expect(sent).toEqual([mouse(3, 76, -45), mouse(4, 76, -45), mouse(3, -76, 45), mouse(4, -76, 45), mouse(0, 76, 45)]);
  } finally {
    input.close();
  }
});

test('Mouse button swap keeps the original remote button through a preference change and blur', () => {
  const { input, options, sent, browser } = fixture();
  const edge = (type: string, buttons: string) => input.mouse({ type, buttons });
  edge('down', 'left');
  options.add('swap-left-right-mouse');
  edge('up', 'left');
  edge('down', 'left');
  edge('down', 'right');
  edge('up', 'right');
  edge('down', 'wheel');
  options.delete('swap-left-right-mouse');
  input.mouse({ type: 'move', buttons: 'left', x: 17, y: 23 });
  browser.dispatchEvent(new Event('blur'));
  edge('up', 'left');
  edge('up', 'wheel');
  expect(sent).toEqual([mouse(9), mouse(10), mouse(17), mouse(9), mouse(10), mouse(33), mouse(16, 17, 23), mouse(18), mouse(34)]);
  input.close();
});

test('Map uses target positions and releases held DOM keys before accepting Flutter keys', () => {
  const { input, key, sent } = fixture('Mac OS');
  expect(input.setKeyboardMode('map')).toBe(true);
  key('keydown', 'ControlRight', 'Control');
  key('keydown', 'KeyA', 'q', { ctrlKey: true });
  input.flutterKey({ name: 'q', usb_hid: 0x70004, down: 'true' });
  input.setKeyboardSource(flutterKeyboardSource);
  key('keyup', 'KeyA', 'q');
  key('keyup', 'ControlRight', 'Control');
  key('keydown', 'KeyA', 'q');
  input.flutterKey({ name: 'é', usb_hid: 0x70004, down: 'true' });
  input.flutterKey({ name: '', usb_hid: 0x04 });
  input.flutterKey({ name: '', usb_hid: 0x700e6, down: 'true' });
  input.allow(false);
  input.flutterKey({ name: '', usb_hid: 0x700e6 });
  expect(sent).toEqual([
    physical(KeyboardMode.Map, 62, true),
    physical(KeyboardMode.Map, 0, true),
    physical(KeyboardMode.Map, 0, false),
    physical(KeyboardMode.Map, 62, false),
    physical(KeyboardMode.Map, 0, true),
    physical(KeyboardMode.Map, 0, false),
    physical(KeyboardMode.Map, 61, true),
    physical(KeyboardMode.Map, 61, false),
  ]);
  input.close();
});

test('Translate sends one sequence per commit and physical Windows shortcut and keypad edges', () => {
  const { input, key, sent, textInput, focusLocalText } = fixture('Windows');
  const sink = textInput();
  expect(sink).not.toBeNull();
  key('keydown', 'KeyQ', 'é');
  key('keyup', 'KeyQ', 'é');
  sink?.dispatchEvent(new Event('compositionstart'));
  key('keydown', 'KeyA', 'Process', { isComposing: true });
  const commit = Object.assign(new Event('compositionend'), { data: '日本語' });
  sink?.dispatchEvent(commit);
  sink?.dispatchEvent(commit);
  key('keyup', 'KeyA', 'a');
  key('keydown', 'ControlRight', 'Control', { ctrlKey: true });
  key('keydown', 'KeyO', 'o', { ctrlKey: true });
  key('keyup', 'KeyO', 'o', { ctrlKey: true });
  key('keyup', 'ControlRight', 'Control');
  key('keydown', 'Numpad7', '7', { getModifierState: (name) => name === 'NumLock' });
  key('keyup', 'Numpad7', '7');
  key('keydown', 'Pause', 'Pause');
  key('keyup', 'Pause', 'Pause');
  focusLocalText();
  key('keydown', 'KeyA', 'a');
  expect(sent).toEqual([
    { $case: 'key_event', value: {
      mode: KeyboardMode.Translate, down: true, press: false, modifiers: [], union: { $case: 'seq', value: 'é' },
    } },
    { $case: 'key_event', value: {
      mode: KeyboardMode.Translate, down: true, press: false, modifiers: [], union: { $case: 'seq', value: '日本語' },
    } },
    physical(KeyboardMode.Translate, 0xe01d, true),
    physical(KeyboardMode.Translate, 0x18, true),
    physical(KeyboardMode.Translate, 0x18, false),
    physical(KeyboardMode.Translate, 0xe01d, false),
    physical(KeyboardMode.Translate, 0x47, true, [ControlKey.NumLock]),
    physical(KeyboardMode.Translate, 0x47, false, [ControlKey.NumLock]),
    ...[true, false].map((down) => ({ $case: 'key_event', value: {
      mode: KeyboardMode.Legacy, down, press: false, modifiers: [], union: { $case: 'control_key', value: ControlKey.Pause },
    } })),
  ]);
  input.close();
});

test('Keyboard availability follows the selected source, peer capability, and input permission', () => {
  const { input, key, sent, browser, enableClipboard } = fixture('Linux', '1.1.9');
  expect(input.keyboardMode()).toBe('');
  expect(input.needsLegacyInputSource()).toBe(true);
  input.setKeyboardSource(flutterKeyboardSource);
  expect(input.keyboardMode()).toBe('legacy');
  input.flutterKey({ name: 'a', usb_hid: 0x70004, down: 'true' });
  browser.dispatchEvent(new Event('blur'));
  input.flutterKey({ name: '', usb_hid: 0x70004 });
  expect(sent.splice(0)).toEqual([
    physical(KeyboardMode.Legacy, 97, true), physical(KeyboardMode.Legacy, 97, false),
  ]);
  input.setPeer('Android', '1.2.0', {}, '');
  expect(input.supportsKeyboardMode('map')).toBe(false);
  input.setKeyboardSource(defaultKeyboardSource);
  expect(input.keyboardMode()).toBe('translate');
  key('keydown', 'Numpad7', '7');
  key('keyup', 'Numpad7', '7');
  key('keydown', 'NumpadEnter', 'Enter');
  key('keyup', 'NumpadEnter', 'Enter');
  expect(sent.splice(0)).toEqual([
    physical(KeyboardMode.Translate, 151, true), physical(KeyboardMode.Translate, 151, false),
    physical(KeyboardMode.Translate, 160, true), physical(KeyboardMode.Translate, 160, false),
  ]);
  input.setPeer('Linux', '1.2.0', { is_wayland: true }, 'translate');
  expect(input.keyboardMode()).toBe('map');
  key('keydown', 'ArrowLeft', 'ArrowLeft');
  key('keyup', 'ArrowLeft', 'ArrowLeft');
  expect(sent.splice(0)).toEqual([
    physical(KeyboardMode.Map, 113, true), physical(KeyboardMode.Map, 113, false),
  ]);
  enableClipboard();
  const flutterListener = jest.fn();
  browser.addEventListener('keydown', flutterListener);
  const clipboard = new BrowserClipboard(browser as unknown as Window, () => true, () => input.hasFocus(),
    () => input.pasteClipboard(false), () => 0, (packet) => sent.push(packet), jest.fn(), () => true);
  for (const source of [defaultKeyboardSource, flutterKeyboardSource]) {
    input.setKeyboardSource(source);
    const paste = key('keydown', 'KeyV', 'v', { ctrlKey: true });
    expect(paste.defaultPrevented).toBe(false);
    key('keyup', 'KeyV', 'v', { ctrlKey: true });
    expect(sent).toHaveLength(0);
    const event = Object.assign(new Event('paste', { cancelable: true }), {
      clipboardData: { getData: () => '你好', files: [] },
    });
    browser.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    expect(sent.splice(0)).toEqual([{ $case: 'clipboard', value: {
      format: 0, width: 0, height: 0, special_name: '', compress: false, content: new TextEncoder().encode('你好'),
    } }, { $case: 'key_event', value: {
      mode: KeyboardMode.Legacy, down: true, press: true, modifiers: [ControlKey.Control], union: { $case: 'chr', value: 118 },
    } }]);
  }
  clipboard.close();
  expect(flutterListener).toHaveBeenCalledTimes(1);
  input.allow(false);
  expect(input.keyboardMode()).toBe('');
  input.setPeer('iOS', '1.5.3', {}, 'map');
  input.allow(true);
  expect(input.keyboardMode()).toBe('');
  input.inputKey({ name: 'CtrlAltDel', press: 'true' });
  expect(sent).toHaveLength(0);
  input.close();
});

test('Touch sends only the supported receiver gesture and ends an active gesture on input loss', () => {
  const { input, sent, options } = fixture();
  const send = (t: string, v: unknown) => input.pointer({ k: 'touch', v: { t, v } });
  const touch = ($case: string, value: unknown) => ({
    $case: 'pointer_device_event', value: { modifiers: [], union: { $case: 'touch_event', value: { union: { $case, value } } } },
  });
  send('scale', 16);
  send('pan_start', { x: 5, y: 6 });
  expect(sent).toHaveLength(0);
  options.add('reverse_mouse_wheel');
  input.setPeer('Windows', '1.5.3', {}, '');
  send('scale', 16);
  send('pan_start', { x: 4, y: 5 });
  input.allow(false);
  expect(sent.splice(0)).toEqual([touch('scale_update', { scale: 16 }), touch('scale_update', { scale: 0 })]);
  input.setPeer('Android', '1.5.3', {}, '');
  input.allow(true);
  send('pan_update', { x: 1, y: 2 });
  send('pan_start', { x: 4, y: 5 });
  send('pan_update', { x: 1, y: -7 });
  send('pan_end', { x: 8, y: 9 });
  send('scale', 16);
  expect(sent).toEqual([
    touch('pan_start', { x: 4, y: 5 }), touch('pan_update', { x: -1, y: 7 }), touch('pan_end', { x: 8, y: 9 }),
  ]);
  input.close();
});

test('Control and Command swap in both keyboard sources and retain the sent modifier through release', () => {
  const { input, key, sent, options, browser } = fixture('Windows');
  options.add('allow_swap_key');
  key('keydown', 'ControlRight', 'Control', { ctrlKey: true });
  options.delete('allow_swap_key');
  input.mouse({ type: 'down', buttons: 'left' });
  input.mouse({ type: 'up', buttons: 'left' });
  key('keyup', 'ControlRight', 'Control');
  input.setPeer('Mac OS', '1.5.3', {}, 'map');
  input.setKeyboardSource(flutterKeyboardSource);
  options.add('allow_swap_key');
  input.flutterKey({ name: 'Meta', usb_hid: 0xe7, down: 'true' });
  input.flutterKey({ name: 'q', usb_hid: 0x04, down: 'true' });
  options.delete('allow_swap_key');
  browser.dispatchEvent(new Event('blur'));
  input.flutterKey({ name: '', usb_hid: 0xe7 });
  input.setKeyboardMode('legacy');
  options.add('allow_swap_key');
  input.flutterKey({ name: 'Control', usb_hid: 0xe4, down: 'true' });
  input.flutterKey({ name: 'q', usb_hid: 0x04, down: 'true' });
  input.flutterKey({ name: '', usb_hid: 0x04 });
  input.flutterKey({ name: '', usb_hid: 0xe4 });
  const legacyMeta = (down: boolean) => ({ $case: 'key_event', value: {
    mode: KeyboardMode.Legacy, down, press: false, modifiers: down ? [ControlKey.Meta] : [], union: { $case: 'control_key', value: ControlKey.Meta },
  } });
  expect(sent).toEqual([
    physical(KeyboardMode.Translate, 0xe05b, true), mouse(9, 0, 0, [ControlKey.Meta]), mouse(10, 0, 0, [ControlKey.Meta]),
    physical(KeyboardMode.Translate, 0xe05b, false),
    physical(KeyboardMode.Map, 59, true), physical(KeyboardMode.Map, 0, true),
    physical(KeyboardMode.Map, 0, false), physical(KeyboardMode.Map, 59, false),
    legacyMeta(true), physical(KeyboardMode.Legacy, 97, true, [ControlKey.Meta]),
    physical(KeyboardMode.Legacy, 97, false, [ControlKey.Meta]), legacyMeta(false),
  ]);
  input.close();
});

test('A Mac browser reserves Cmd+V for local paste even when it sends Control to the peer', () => {
  const { input, key, sent, enableClipboard, options, browser } = fixture('Linux', '1.5.3', {}, true);
  options.add('allow_swap_key');
  enableClipboard();
  key('keydown', 'ControlLeft', 'Control', { ctrlKey: true });
  key('keydown', 'KeyV', 'v', { ctrlKey: true });
  key('keyup', 'ControlLeft', 'Control');
  const repeat = key('keydown', 'KeyV', 'v', { metaKey: true, repeat: true });
  expect(repeat.defaultPrevented).toBe(true);
  key('keyup', 'KeyV', 'v', { metaKey: true });
  const clipboard = new BrowserClipboard(browser as unknown as Window, () => true, () => input.hasFocus(),
    () => input.pasteClipboard(false), () => 0, (packet) => sent.push(packet), jest.fn(), () => true);
  key('keydown', 'MetaLeft', 'Meta', { metaKey: true });
  expect(key('keydown', 'KeyV', 'v', { metaKey: true }).defaultPrevented).toBe(false);
  browser.dispatchEvent(Object.assign(new Event('paste', { cancelable: true }), {
    clipboardData: { getData: () => 'sample', files: [] },
  }));
  key('keyup', 'KeyV', 'v', { metaKey: true });
  key('keyup', 'MetaLeft', 'Meta');
  expect(sent).toEqual([
    physical(KeyboardMode.Translate, 133, true),
    physical(KeyboardMode.Translate, 55, true),
    physical(KeyboardMode.Translate, 133, false),
    physical(KeyboardMode.Translate, 55, true),
    physical(KeyboardMode.Translate, 55, false),
    physical(KeyboardMode.Translate, 37, true),
    { $case: 'clipboard', value: {
      format: 0, width: 0, height: 0, special_name: '', compress: false, content: new TextEncoder().encode('sample'),
    } },
    { $case: 'key_event', value: {
      mode: KeyboardMode.Legacy, down: true, press: true, modifiers: [ControlKey.Control], union: { $case: 'chr', value: 118 },
    } },
    physical(KeyboardMode.Translate, 37, false),
  ]);
  clipboard.close();
  input.close();
});
