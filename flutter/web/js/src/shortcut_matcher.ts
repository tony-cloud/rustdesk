import { parseObject, text } from './settings';

const keys = new Map([
  ['ArrowLeft', 'arrow_left'], ['ArrowRight', 'arrow_right'], ['ArrowUp', 'arrow_up'], ['ArrowDown', 'arrow_down'],
  ['Enter', 'enter'], ['NumpadEnter', 'enter'], ['Escape', 'escape'], ['Space', 'space'],
  ['PageUp', 'page_up'], ['PageDown', 'page_down'], ['Delete', 'delete'], ['Backspace', 'backspace'],
  ['Home', 'home'], ['End', 'end'], ['Insert', 'insert'], ['Tab', 'tab'],
]);

function shortcutKey(code: string): string {
  const fixed = keys.get(code);
  if (fixed) return fixed;
  if (/^Key[A-Z]$/.test(code)) return code.slice(3).toLowerCase();
  if (/^Digit[0-9]$/.test(code)) return code.slice(5);
  if (/^F(?:[1-9]|1[0-2])$/.test(code)) return code.toLowerCase();
  return '';
}

export class ShortcutMatcher {
  private bindings = new Map<string, string>();

  constructor(private apple: boolean, private onTriggered: (action: string) => void) {}

  reload(json: string): void {
    const { enabled, pass_through, bindings } = parseObject(json);
    this.bindings = new Map();
    if (enabled !== true || pass_through === true || !Array.isArray(bindings)) return;
    for (const binding of bindings) {
      const { action, key, mods } = binding ?? {};
      if (typeof action !== 'string' || typeof key !== 'string' || !Array.isArray(mods) || !mods.length) continue;
      const signature = `${key}:${[...new Set(mods)].sort().join('+')}`;
      if (!this.bindings.has(signature)) this.bindings.set(signature, action);
    }
  }

  consume(event: KeyboardEvent): boolean {
    const key = shortcutKey(event.code);
    if (!key || event.isComposing || event.getModifierState('AltGraph')) return false;
    const mods: string[] = [];
    if (this.apple && event.metaKey) mods.push('primary');
    if (event.ctrlKey) mods.push(this.apple ? 'ctrl' : 'primary');
    if (event.altKey) mods.push('alt');
    if (event.shiftKey) mods.push('shift');
    const action = this.bindings.get(`${key}:${mods.sort().join('+')}`);
    if (!text(action)) return false;
    if (!event.repeat && action) this.onTriggered(action);
    return true;
  }
}
