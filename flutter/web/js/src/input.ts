import { versionNumber } from './common';
import { ControlKey, type KeyEvent, KeyboardMode, type Message, MouseEvent, type TouchEvent } from './generated/message';
import { flutterKeyCode, remoteKeyCode } from './key_codes';
import { text } from './settings';

type SendInput = (message: NonNullable<Message['union']>) => void;
type KeyValue = NonNullable<KeyEvent['union']>;
type KeyStroke = { value: KeyValue; mode: KeyboardMode; flags: ControlKey[]; modifier?: ControlKey };
type Touch = NonNullable<TouchEvent['union']>;
type Position = { x: number; y: number };
type InputOption = 'allow_swap_key' | 'swap-left-right-mouse' | 'reverse_mouse_wheel';

const keyboardModes = new Map([
  ['map', KeyboardMode.Map], ['translate', KeyboardMode.Translate], ['legacy', KeyboardMode.Legacy],
]);
export const defaultKeyboardSource = 'Input source 1';
export const flutterKeyboardSource = 'Input source 2';

const mouseTypes = new Map([['move', 0], ['down', 1], ['up', 2], ['wheel', 3], ['trackpad', 4], ['move_relative', 5]]);
const mouseButtons = new Map([['left', 1], ['right', 2], ['wheel', 4], ['back', 8], ['forward', 16]]);
const toolbarKeys = new Map([[0x7f, 'AudioVolumeMute'], [0x80, 'AudioVolumeUp'], [0x81, 'AudioVolumeDown'], [0x66, 'Power']]);
const modifierNames = new Set(['AltLeft', 'AltRight', 'ControlLeft', 'ControlRight', 'ShiftLeft', 'ShiftRight', 'MetaLeft', 'MetaRight']);
const swappedModifierCodes = new Map([
  [ControlKey.Control, 'MetaLeft'], [ControlKey.RControl, 'MetaLeft'],
  [ControlKey.Meta, 'ControlLeft'], [ControlKey.RWin, 'ControlLeft'],
]);
const pointerModifierCodes = [
  [ControlKey.Control, ['ControlLeft', 'ControlRight']],
  [ControlKey.Meta, ['MetaLeft', 'MetaRight']],
] as const;
const controls = new Map<string, ControlKey>([
  ['Alt', ControlKey.Alt], ['AltLeft', ControlKey.Alt], ['AltRight', ControlKey.RAlt], ['AltGraph', ControlKey.RAlt],
  ['Control', ControlKey.Control], ['ControlLeft', ControlKey.Control], ['ControlRight', ControlKey.RControl],
  ['Shift', ControlKey.Shift], ['ShiftLeft', ControlKey.Shift], ['ShiftRight', ControlKey.RShift],
  ['Meta', ControlKey.Meta], ['MetaLeft', ControlKey.Meta], ['MetaRight', ControlKey.RWin],
  ['OS', ControlKey.Meta], [' ', ControlKey.Space], ['Space', ControlKey.Space],
  ['Backspace', ControlKey.Backspace], ['Delete', ControlKey.Delete], ['Enter', ControlKey.Return],
  ['NumpadEnter', ControlKey.NumpadEnter], ['Tab', ControlKey.Tab], ['Escape', ControlKey.Escape],
  ['ArrowLeft', ControlKey.LeftArrow], ['ArrowRight', ControlKey.RightArrow],
  ['ArrowUp', ControlKey.UpArrow], ['ArrowDown', ControlKey.DownArrow],
  ['LeftArrow', ControlKey.LeftArrow], ['RightArrow', ControlKey.RightArrow],
  ['UpArrow', ControlKey.UpArrow], ['DownArrow', ControlKey.DownArrow], ['Return', ControlKey.Return],
  ['Home', ControlKey.Home], ['End', ControlKey.End], ['Insert', ControlKey.Insert], ['PageUp', ControlKey.PageUp],
  ['PageDown', ControlKey.PageDown], ['CapsLock', ControlKey.CapsLock], ['NumLock', ControlKey.NumLock],
  ['ContextMenu', ControlKey.Apps], ['PrintScreen', ControlKey.Snapshot], ['ScrollLock', ControlKey.Scroll],
  ['Pause', ControlKey.Pause], ['CtrlAltDel', ControlKey.CtrlAltDel], ['LockScreen', ControlKey.LockScreen],
  ['AudioVolumeUp', ControlKey.VolumeUp], ['AudioVolumeDown', ControlKey.VolumeDown],
  ['AudioVolumeMute', ControlKey.VolumeMute], ['Power', ControlKey.Power],
  ['F1', ControlKey.F1], ['F2', ControlKey.F2], ['F3', ControlKey.F3], ['F4', ControlKey.F4],
  ['F5', ControlKey.F5], ['F6', ControlKey.F6], ['F7', ControlKey.F7], ['F8', ControlKey.F8],
  ['F9', ControlKey.F9], ['F10', ControlKey.F10], ['F11', ControlKey.F11], ['F12', ControlKey.F12],
  ['NumpadAdd', ControlKey.Add], ['NumpadSubtract', ControlKey.Subtract], ['NumpadMultiply', ControlKey.Multiply],
  ['NumpadDivide', ControlKey.Divide], ['NumpadDecimal', ControlKey.Decimal], ['NumpadEqual', ControlKey.Equals],
  ['NumpadComma', ControlKey.Separator],
]);
for (let i = 0; i < 10; i++) controls.set(`Numpad${i}`, ControlKey.Numpad0 + i);

const modifiers = (alt: boolean, ctrl: boolean, shift: boolean, meta: boolean): ControlKey[] => [
  ...(alt ? [ControlKey.Alt] : []), ...(ctrl ? [ControlKey.Control] : []),
  ...(shift ? [ControlKey.Shift] : []), ...(meta ? [ControlKey.Meta] : []),
];
const payloadModifiers = (payload: Record<string, unknown>): ControlKey[] => modifiers(
  payload.alt === 'true', payload.ctrl === 'true', payload.shift === 'true', payload.command === 'true',
);

function swapControlCommand(key: ControlKey): ControlKey {
  return controls.get(swappedModifierCodes.get(key) ?? '') ?? key;
}

function physicalCharacter(code: string, character: string): string {
  const ascii = /^(?:Key([A-Z])|Digit([0-9]))$/.exec(code);
  return ascii ? (ascii[1] ?? ascii[2]).toLowerCase() : character;
}

function keyValue(name: string, code = ''): KeyValue | undefined {
  const control = controls.get(code) ?? controls.get(name);
  if (control !== undefined) return { $case: 'control_key', value: control };
  const letter = physicalCharacter(code, name);
  const scalar = Array.from(letter);
  if (scalar.length === 1) return { $case: 'chr', value: scalar[0].codePointAt(0) ?? 0 };
}

function int32(value: unknown): number {
  const number = Number(value ?? 0);
  return Number.isInteger(number) && number >= -0x80000000 && number <= 0x7fffffff ? number : 0;
}

function pointerPosition(value: unknown): Position | undefined {
  if (value === null || typeof value !== 'object' || !('x' in value) || !('y' in value)) return;
  const { x, y } = value;
  if (typeof x === 'number' && x === int32(x) && typeof y === 'number' && y === int32(y)) return { x, y };
}

function isEditable(target: unknown): boolean {
  if (!target || typeof target !== 'object' || !('tagName' in target)) return false;
  const element = target as HTMLElement;
  return element.isContentEditable || /^(?:INPUT|TEXTAREA|SELECT)$/.test(element.tagName);
}

function lockFlags(code: string, caps: boolean, num: boolean): ControlKey[] {
  if (caps && /^Key[A-Z]$/.test(code)) return [ControlKey.CapsLock];
  if (num && code.startsWith('Numpad')) return [ControlKey.NumLock];
  return [];
}

export class BrowserInput {
  private pressed = new Map<string, KeyStroke>();
  private semanticKeys = new Map<string, KeyValue>();
  private buttons = new Map<number, number>();
  private permission = false;
  private inside = false;
  private source = defaultKeyboardSource;
  private requestedMode = '';
  private platform = '';
  private modern = false;
  private wayland = false;
  private textInput?: HTMLTextAreaElement;
  private composing = false;
  private scaleActive = false;
  private pan?: Position;
  private pasteDown = false;
  private readonly events = new AbortController();

  constructor(
    private browser: Window, private send: SendInput, private consumeShortcut: (event: KeyboardEvent) => boolean,
    private localPasteEnabled: (metaPressed: boolean) => boolean, private optionEnabled: (name: InputOption) => boolean,
  ) {
    const options = { capture: true, signal: this.events.signal };
    browser.addEventListener('keydown', this.keydown, options);
    browser.addEventListener('keyup', this.keyup, options);
    browser.addEventListener('blur', (event) => {
      if (event.target === browser) this.blur();
    }, options);
    browser.addEventListener('focus', (event) => {
      if (event.target === browser) this.syncTextInput();
    }, options);
    browser.document.addEventListener('visibilitychange', () => {
      if (browser.document.hidden) this.blur();
      else this.syncTextInput();
    }, options);
  }

  setPeer(platform: string, version: string, additions: unknown, mode: string): void {
    this.release();
    this.platform = platform.toLowerCase();
    this.modern = versionNumber(version) >= versionNumber('1.2.0');
    this.wayland = this.platform === 'linux' && additions !== null && typeof additions === 'object' &&
      'is_wayland' in additions && additions.is_wayland === true;
    this.requestedMode = mode;
    this.syncTextInput();
  }

  setKeyboardSource(source: string): void {
    const selected = source === flutterKeyboardSource ? flutterKeyboardSource : defaultKeyboardSource;
    if (this.source === selected) return;
    this.releaseKeys();
    this.source = selected;
    this.syncTextInput();
  }

  setKeyboardMode(mode: string): boolean {
    if (!this.supportsKeyboardMode(mode)) return false;
    if (this.keyboardMode() !== mode) this.releaseKeys();
    this.requestedMode = mode;
    this.syncTextInput();
    return true;
  }

  supportsKeyboardMode(mode: string): boolean {
    if (!this.maySendInput()) return false;
    if (mode === 'map') return this.modern && ['windows', 'linux', 'mac os'].includes(this.platform);
    if (this.wayland) return false;
    if (mode === 'translate') return this.modern && this.source === defaultKeyboardSource;
    return mode === 'legacy' && this.source === flutterKeyboardSource;
  }

  keyboardMode(): string {
    if (this.supportsKeyboardMode(this.requestedMode)) return this.requestedMode;
    return ['translate', 'map', 'legacy'].find((mode) => this.supportsKeyboardMode(mode)) ?? '';
  }

  needsLegacyInputSource(): boolean {
    return this.maySendInput() && !this.modern && !this.wayland && this.source === defaultKeyboardSource;
  }

  allow(allowed: boolean): void {
    if (!allowed) this.blur();
    this.permission = allowed;
    if (allowed) this.syncTextInput();
  }

  enter(inside: boolean): void {
    this.inside = inside;
    if (!inside) this.blur();
    else this.syncTextInput();
  }

  close(): void {
    this.allow(false);
    this.events.abort();
  }

  hasFocus(): boolean {
    const document = this.browser.document;
    let element = document.activeElement;
    while (element?.shadowRoot?.activeElement) element = element.shadowRoot.activeElement;
    return this.maySendInput() && this.inside && !document.hidden && document.hasFocus() &&
      (element === this.textInput || !isEditable(element));
  }

  ownsTextInput(target: EventTarget | null): boolean {
    return target !== null && target === this.textInput;
  }

  private maySendInput(): boolean {
    return this.permission && !!this.platform && this.platform !== 'ios';
  }

  private syncTextInput(): void {
    if (this.keyboardMode() !== 'translate' || !this.hasFocus()) {
      this.removeTextInput();
      return;
    }
    if (this.textInput) return;
    const document = this.browser.document;
    const sink = document.createElement('textarea');
    sink.tabIndex = -1;
    sink.inputMode = 'none';
    sink.autocapitalize = 'off';
    sink.autocomplete = 'off';
    sink.spellcheck = false;
    sink.setAttribute('aria-label', 'Remote keyboard input');
    sink.style.cssText = 'position:fixed;inset:0 auto auto 0;width:1px;height:1px;opacity:0;pointer-events:none';
    sink.addEventListener('compositionstart', () => { this.composing = true; });
    sink.addEventListener('compositionend', (event) => {
      if (!this.ownsTextInput(event.target) || !this.hasFocus() || !this.composing) return;
      this.composing = false;
      sink.value = '';
      this.commitText(event.data);
    });
    sink.addEventListener('blur', () => {
      if (this.textInput === sink) this.blur();
    });
    this.textInput = sink;
    // Flutter restores focus to its own view after viewport pointerdown.
    const view = document.activeElement?.closest('flutter-view') ?? document.querySelector('flutter-view');
    (view ?? document.body).append(sink);
    sink.focus({ preventScroll: true });
  }

  private removeTextInput(): void {
    const sink = this.textInput;
    this.textInput = undefined;
    this.composing = false;
    sink?.remove();
  }

  private keydown = (event: KeyboardEvent): void => {
    if (this.source !== defaultKeyboardSource) return;
    if (!this.hasFocus() || event.composedPath().some((target) => !this.ownsTextInput(target) && isEditable(target))) return;
    const mode = keyboardModes.get(this.keyboardMode());
    if (this.consumeShortcut(event)) {
      event.preventDefault();
      return;
    }
    const id = event.code || event.key;
    if (!event.isComposing && event.code === 'KeyV' && !this.pressed.has(id) && event.ctrlKey !== event.metaKey &&
      !event.altKey && !event.shiftKey && this.localPasteEnabled(event.metaKey)) {
      this.pasteDown = true;
      event.stopImmediatePropagation();
      return;
    }
    if (mode === undefined) return;
    if (mode === KeyboardMode.Translate) {
      if (this.composing || event.isComposing || event.key === 'Dead' || event.key === 'Process' || event.key === 'AltGraph') return;
      const textKey = !event.code.startsWith('Numpad') && Array.from(event.key).length === 1 &&
        (event.getModifierState('AltGraph') || (!event.altKey && !event.ctrlKey && !event.metaKey));
      if (textKey) {
        event.preventDefault();
        this.commitText(event.key);
        return;
      }
    }
    const flags = lockFlags(event.code, event.getModifierState('CapsLock'), event.getModifierState('NumLock'));
    const stroke = this.pressed.get(id) ?? this.physicalKey(mode, event.code, flags);
    if (!stroke) return;
    event.preventDefault();
    if (!event.repeat || this.pressed.has(id)) this.sendEdge(id, stroke);
  };

  private keyup = (event: KeyboardEvent): void => {
    if (this.pasteDown && event.code === 'KeyV') {
      this.pasteDown = false;
      event.stopImmediatePropagation();
      return;
    }
    if (this.source !== defaultKeyboardSource) return;
    const id = event.code || event.key;
    if (!this.pressed.has(id)) return;
    event.preventDefault();
    this.sendEdge(id);
  };

  private physicalKey(mode: KeyboardMode, code: string, flags: ControlKey[]): KeyStroke | undefined {
    if (this.platform === 'windows' && code === 'Pause') {
      return { value: { $case: 'control_key', value: ControlKey.Pause }, mode: KeyboardMode.Legacy, flags };
    }
    const mapped = this.mappedModifierCode(code);
    const remote = remoteKeyCode(this.platform, mapped);
    if (remote !== undefined) return {
      value: { $case: 'chr', value: remote }, mode, flags,
      modifier: modifierNames.has(mapped) ? controls.get(mapped) : undefined,
    };
  }

  private mappedModifierCode(code: string): string {
    const modifier = controls.get(code);
    const swapped = modifier === undefined ? undefined : swappedModifierCodes.get(modifier);
    return swapped && this.optionEnabled('allow_swap_key') ? swapped : code;
  }

  private sendEdge(id: string, down?: KeyStroke): void {
    const stroke = this.pressed.get(id) ?? down;
    if (!stroke) return;
    if (down) this.pressed.set(id, stroke);
    else {
      this.pressed.delete(id);
      if (stroke.modifier !== undefined && [...this.pressed.values()].some((other) => other.modifier === stroke.modifier)) return;
    }
    const flags = stroke.mode === KeyboardMode.Legacy
      ? [...new Set([...stroke.flags, ...this.legacyModifiers()])]
      : stroke.flags;
    this.key(stroke.value, !!down, false, flags, stroke.mode);
  }

  private legacyModifiers(): ControlKey[] {
    return [...this.pressed.values()].flatMap(({ modifier }) => modifier === undefined ? [] : [modifier]);
  }

  private key(value: KeyValue, down: boolean, press = false, flags: ControlKey[] = [], mode = KeyboardMode.Legacy): void {
    if (!this.maySendInput()) return;
    this.send({ $case: 'key_event', value: { union: value, down, press, modifiers: flags, mode } });
  }

  private commitText(value: string): void {
    if (value) this.key({ $case: 'seq', value }, true, false, [], KeyboardMode.Translate);
  }

  private releaseKeys(): void {
    for (const id of [...this.pressed.keys()].reverse()) this.sendEdge(id);
  }

  private release(): void {
    this.releaseKeys();
    for (const value of [...this.semanticKeys.values()].reverse()) this.key(value, false);
    this.semanticKeys.clear();
    const buttons = new Set(this.buttons.values());
    this.buttons.clear();
    this.pasteDown = false;
    if (this.maySendInput()) {
      for (const button of buttons) this.send({ $case: 'mouse_event', value: MouseEvent.fromPartial({ mask: 2 | (button << 3) }) });
      if (this.scaleActive) this.sendTouch({ $case: 'scale_update', value: { scale: 0 } });
      if (this.pan) this.sendTouch({ $case: 'pan_end', value: this.pan });
    }
    this.scaleActive = false;
    this.pan = undefined;
  }

  private blur(): void {
    this.release();
    this.removeTextInput();
  }

  pasteClipboard(mac: boolean): void {
    this.key({ $case: 'chr', value: 118 }, true, true, modifiers(false, !mac, false, mac));
  }

  inputText(value: string): void {
    if (value) this.key({ $case: 'seq', value }, true, true);
  }

  inputKey(payload: Record<string, unknown>): void {
    const name = text(payload.name);
    const swap = this.optionEnabled('allow_swap_key');
    let value = keyValue(name);
    if (!value) return;
    if (swap && value.$case === 'control_key') value = { ...value, value: swapControlCommand(value.value) };
    value = this.semanticKeys.get(name) ?? value;
    const down = payload.down === 'true';
    const press = payload.press === 'true';
    if (!this.maySendInput()) return;
    if (down && !press) this.semanticKeys.set(name, value);
    else this.semanticKeys.delete(name);
    const flags = payloadModifiers(payload);
    this.key(value, down, press, swap ? flags.map(swapControlCommand) : flags);
  }

  flutterKey(payload: Record<string, unknown>): void {
    if (payload.name === 'flutter_key') {
      const name = toolbarKeys.get(Number(payload.usb_hid));
      if (name !== undefined) this.inputKey({ name, down: payload.down });
      return;
    }
    if (this.source !== flutterKeyboardSource || !this.hasFocus()) return;
    const mode = keyboardModes.get(this.keyboardMode());
    if (mode === undefined) return;
    const name = text(payload.name);
    const usage = Number(payload.usb_hid);
    if (!Number.isSafeInteger(usage) || usage < 0) return;
    const code = flutterKeyCode(usage);
    const id = code || String(usage);
    if (payload.down !== 'true') {
      this.sendEdge(id);
      return;
    }
    const locks = Number(payload.lock_modes);
    const flags = lockFlags(code, (locks & 2) !== 0, (locks & 4) !== 0);
    if (mode === KeyboardMode.Legacy) {
      const shortcut = this.legacyModifiers().some((key) => key !== ControlKey.Shift && key !== ControlKey.RShift);
      const mapped = this.mappedModifierCode(code);
      const value = controls.has(mapped) || shortcut ? keyValue(name, mapped) : keyValue(name) ?? keyValue(name, mapped);
      if (value) this.sendEdge(id, { value, flags, mode, modifier: modifierNames.has(mapped) ? controls.get(mapped) : undefined });
    } else {
      const stroke = this.physicalKey(mode, code, flags);
      if (stroke) this.sendEdge(id, stroke);
    }
  }

  pointer(payload: Record<string, unknown>): void {
    if (!this.maySendInput() || payload.k !== 'touch') return;
    const event = payload.v;
    if (event === null || typeof event !== 'object' || !('t' in event) || !('v' in event)) return;
    switch (event.t) {
      case 'scale': {
        const scale = event.v;
        if (this.platform !== 'windows' || typeof scale !== 'number' || scale !== int32(scale)) return;
        if (scale === 0 && !this.scaleActive) return;
        this.scaleActive = scale !== 0;
        this.sendTouch({ $case: 'scale_update', value: { scale } });
        return;
      }
      case 'pan_start':
      case 'pan_update':
      case 'pan_end': {
        let position = pointerPosition(event.v);
        if (this.platform !== 'android' || !position) return;
        if (event.t === 'pan_start' ? this.pan : !this.pan) return;
        if (event.t === 'pan_start') this.pan = position;
        if (event.t === 'pan_end') this.pan = undefined;
        if (event.t === 'pan_update' && this.optionEnabled('reverse_mouse_wheel')) {
          position = { x: int32(-position.x), y: int32(-position.y) };
        }
        this.sendTouch({ $case: event.t, value: position }, payload);
      }
    }
  }

  private sendTouch(touch: Touch, payload: Record<string, unknown> = {}): void {
    this.send({ $case: 'pointer_device_event', value: {
      union: { $case: 'touch_event', value: { union: touch } },
      modifiers: payloadModifiers(payload),
    } });
  }

  mouse(payload: Record<string, unknown>): void {
    if (!this.maySendInput()) return;
    const type = mouseTypes.get(text(payload.type) || 'move');
    if (type === undefined) return;
    const button = mouseButtons.get(text(payload.buttons)) ?? 0;
    const held = this.buttons.get(button);
    let mapped = held ?? button;
    if (held === undefined && type !== 2 && (button === 1 || button === 2) && this.optionEnabled('swap-left-right-mouse')) {
      mapped = button === 1 ? 2 : 1;
    }
    if (type === 1 && button) {
      const alreadyHeld = held === undefined && [...this.buttons.values()].includes(mapped);
      this.buttons.set(button, mapped);
      if (alreadyHeld) return;
    } else if (type === 2 && button) {
      if (held === undefined) return;
      this.buttons.delete(button);
      if ([...this.buttons.values()].includes(held)) return;
    }
    let x = int32(payload.x);
    let y = int32(payload.y);
    if ((type === 3 || type === 4) && this.optionEnabled('reverse_mouse_wheel')) {
      x = int32(-x);
      y = int32(-y);
    }
    this.send({ $case: 'mouse_event', value: {
      mask: type | (mapped << 3), x, y, modifiers: this.mouseModifiers(payload),
    } });
  }

  private mouseModifiers(payload: Record<string, unknown>): ControlKey[] {
    const flags = payloadModifiers(payload);
    const { Control, Meta } = ControlKey;
    const hasControlCommand = flags.includes(Control) || flags.includes(Meta);
    if (!hasControlCommand && !this.pressed.size) return flags;
    const heldModifiers = pointerModifierCodes.map(([key, codes]) => ({
      key, held: codes.flatMap<ControlKey>((code) => {
        const modifier = this.pressed.get(code)?.modifier;
        if (modifier === undefined) return [];
        return [modifier === ControlKey.RControl ? Control : modifier === ControlKey.RWin ? Meta : modifier];
      }),
    }));
    if (!hasControlCommand && heldModifiers.every(({ held }) => !held.length)) return flags;
    const swap = this.optionEnabled('allow_swap_key');
    if (!swap && heldModifiers.every(({ key, held }) => held.every((modifier) => modifier === key))) return flags;
    const mapped = new Set<ControlKey>(flags.filter((key) => key !== Control && key !== Meta));
    for (const { key, held } of heldModifiers) {
      const opposite = swapControlCommand(key);
      // Source 1 can have held keys even when Flutter supplies no mouse modifier flags.
      if (held.length && (swap || held.includes(opposite))) held.forEach((modifier) => mapped.add(modifier));
      else if (flags.includes(key)) mapped.add(swap ? opposite : key);
    }
    return [...mapped];
  }
}
