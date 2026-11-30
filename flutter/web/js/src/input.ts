import { ControlKey, KeyEvent, KeyboardMode, type Message, MouseEvent } from './generated/message';
import { text } from './settings';

type SendInput = (message: NonNullable<Message['union']>) => void;
type KeyValue = NonNullable<KeyEvent['union']>;

const mouseTypes = new Map([['move', 0], ['down', 1], ['up', 2], ['wheel', 3], ['trackpad', 4], ['move_relative', 5]]);
const mouseButtons = new Map([['left', 1], ['right', 2], ['wheel', 4], ['back', 8], ['forward', 16]]);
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
  ['F1', ControlKey.F1], ['F2', ControlKey.F2], ['F3', ControlKey.F3], ['F4', ControlKey.F4],
  ['F5', ControlKey.F5], ['F6', ControlKey.F6], ['F7', ControlKey.F7], ['F8', ControlKey.F8],
  ['F9', ControlKey.F9], ['F10', ControlKey.F10], ['F11', ControlKey.F11], ['F12', ControlKey.F12],
  ['NumpadAdd', ControlKey.Add], ['NumpadSubtract', ControlKey.Subtract], ['NumpadMultiply', ControlKey.Multiply],
  ['NumpadDivide', ControlKey.Divide], ['NumpadDecimal', ControlKey.Decimal], ['NumpadEqual', ControlKey.Equals],
]);
for (let i = 0; i < 10; i++) controls.set(`Numpad${i}`, ControlKey.Numpad0 + i);

const modifiers = (alt: boolean, ctrl: boolean, shift: boolean, meta: boolean): ControlKey[] => [
  ...(alt ? [ControlKey.Alt] : []), ...(ctrl ? [ControlKey.Control] : []),
  ...(shift ? [ControlKey.Shift] : []), ...(meta ? [ControlKey.Meta] : []),
];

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

export class BrowserInput {
  private pressed = new Map<string, KeyValue>();
  private buttons = new Set<number>();
  private permission = false;
  private inside = false;
  private consumed = new Set<string>();
  private readonly events = new AbortController();

  constructor(
    private browser: Window, private send: SendInput, private consumeShortcut: (event: KeyboardEvent) => boolean,
    private localPasteEnabled: () => boolean,
  ) {
    const options = { capture: true, signal: this.events.signal };
    browser.addEventListener('keydown', this.keydown, options);
    browser.addEventListener('keyup', this.keyup, options);
    browser.addEventListener('blur', this.release, options);
    browser.addEventListener('compositionend', (event) => {
      if (this.hasFocus() && event.data) this.inputText(event.data);
    }, options);
    browser.document.addEventListener('visibilitychange', () => {
      if (browser.document.hidden) this.release();
    }, options);
  }

  allow(allowed: boolean): void {
    if (!allowed) this.release();
    this.permission = allowed;
  }

  enter(inside: boolean): void {
    if (!inside) this.release();
    this.inside = inside;
  }

  close(): void {
    this.allow(false);
    this.events.abort();
  }

  hasFocus(): boolean {
    const element = this.browser.document.activeElement;
    if (element && /^(?:INPUT|TEXTAREA|SELECT)$/.test(element.tagName)) return false;
    return this.permission && this.inside;
  }

  private keydown = (event: KeyboardEvent): void => {
    if (!this.hasFocus() || event.isComposing || event.key === 'Dead' || event.key === 'Process') return;
    if (this.consumeShortcut(event)) {
      this.consumed.add(event.code);
      event.preventDefault();
      return;
    }
    if (this.localPasteEnabled() && event.code === 'KeyV' && (event.ctrlKey !== event.metaKey) && !event.altKey) {
      event.stopImmediatePropagation();
      return;
    }
    const flags = modifiers(event.altKey, event.ctrlKey, event.shiftKey, event.metaKey);
    const textKey = Array.from(event.key).length === 1 &&
      (event.getModifierState('AltGraph') || (!event.altKey && !event.ctrlKey && !event.metaKey));
    if (textKey) {
      event.preventDefault();
      this.inputText(event.key);
      return;
    }
    const value = keyValue(event.key, event.code);
    if (!value) return;
    event.preventDefault();
    this.pressed.set(event.code || event.key, value);
    this.key(value, true, false, flags);
  };

  private keyup = (event: KeyboardEvent): void => {
    if (this.consumed.delete(event.code)) {
      event.preventDefault();
      return;
    }
    const id = event.code || event.key;
    const value = this.pressed.get(id);
    if (!value) return;
    this.pressed.delete(id);
    event.preventDefault();
    this.key(value, false, false, modifiers(event.altKey, event.ctrlKey, event.shiftKey, event.metaKey));
  };

  private key(value: KeyValue, down: boolean, press = false, flags: ControlKey[] = []): void {
    if (!this.permission) return;
    this.send({ $case: 'key_event', value: { union: value, down, press, modifiers: flags, mode: KeyboardMode.Legacy } });
  }

  private release = (): void => {
    const keys = [...this.pressed.values()].reverse();
    const buttons = [...this.buttons];
    this.pressed.clear();
    this.buttons.clear();
    this.consumed.clear();
    for (const value of keys) this.key(value, false);
    if (this.permission) {
      for (const button of buttons) this.send({ $case: 'mouse_event', value: MouseEvent.fromPartial({ mask: 2 | (button << 3) }) });
    }
  };

  pasteClipboard(mac: boolean): void {
    this.key({ $case: 'chr', value: 118 }, true, true, modifiers(false, !mac, false, mac));
  }

  inputText(value: string): void {
    if (value) this.key({ $case: 'seq', value }, true, true);
  }

  inputKey(payload: Record<string, unknown>): void {
    const name = text(payload.name);
    const value = keyValue(name);
    if (!value) return;
    const down = payload.down === 'true';
    const press = payload.press === 'true';
    if (down && !press) this.pressed.set(name, value);
    else this.pressed.delete(name);
    this.key(value, down, press, modifiers(payload.alt === 'true', payload.ctrl === 'true', payload.shift === 'true', payload.command === 'true'));
  }

  flutterKey(payload: Record<string, unknown>): void {
    const name = text(payload.name);
    const usage = Number(payload.usb_hid) & 0xffff;
    const code = usage >= 4 && usage <= 29 ? `Key${String.fromCharCode(65 + usage - 4)}` : '';
    const down = payload.down === 'true';
    if (code && Array.from(name).length === 1) {
      if (down) this.inputText(name);
      return;
    }
    const value = keyValue(name, code);
    if (!value) return;
    const id = String(payload.usb_hid);
    if (down) this.pressed.set(id, value);
    else this.pressed.delete(id);
    this.key(value, down);
  }

  mouse(payload: Record<string, unknown>): void {
    if (!this.permission) return;
    const type = mouseTypes.get(text(payload.type) || 'move');
    if (type === undefined) return;
    const button = mouseButtons.get(text(payload.buttons)) ?? 0;
    if (type === 1 && button) this.buttons.add(button);
    if (type === 2) this.buttons.delete(button);
    this.send({ $case: 'mouse_event', value: {
      mask: type | (button << 3), x: int32(payload.x), y: int32(payload.y),
      modifiers: modifiers(payload.alt === 'true', payload.ctrl === 'true', payload.shift === 'true', payload.command === 'true'),
    } });
  }
}
