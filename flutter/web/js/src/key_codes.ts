/*!
 * Key codes transcribed from rustdesk-org/rdev at
 * https://github.com/rustdesk-org/rdev/tree/0904f23ce496e255461a98848b85c11fa5a62eab/src/keycodes
 *
 * MIT License
 *
 * Copyright (c) 2020 Nicolas Patry
 *
 * Permission is hereby granted, free of charge, to any person obtaining a copy
 * of this software and associated documentation files (the "Software"), to deal
 * in the Software without restriction, including without limitation the rights
 * to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 * copies of the Software, and to permit persons to whom the Software is
 * furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be included in all
 * copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 * AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 * OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 * SOFTWARE.
 */

type KeyCodes = readonly [
  dom: string, hid: number | undefined, windows: number | undefined,
  linux: number | undefined, macos: number | undefined, android: number | undefined,
];

// Android's keypad and volume codes come from android.view.KeyEvent.
const keyCodes: KeyCodes[] = [
  ['KeyA', 0x4, 0x1e, 38, 0, 29],
  ['KeyB', 0x5, 0x30, 56, 11, 30],
  ['KeyC', 0x6, 0x2e, 54, 8, 31],
  ['KeyD', 0x7, 0x20, 40, 2, 32],
  ['KeyE', 0x8, 0x12, 26, 14, 33],
  ['KeyF', 0x9, 0x21, 41, 3, 34],
  ['KeyG', 0xa, 0x22, 42, 5, 35],
  ['KeyH', 0xb, 0x23, 43, 4, 36],
  ['KeyI', 0xc, 0x17, 31, 34, 37],
  ['KeyJ', 0xd, 0x24, 44, 38, 38],
  ['KeyK', 0xe, 0x25, 45, 40, 39],
  ['KeyL', 0xf, 0x26, 46, 37, 40],
  ['KeyM', 0x10, 0x32, 58, 46, 41],
  ['KeyN', 0x11, 0x31, 57, 45, 42],
  ['KeyO', 0x12, 0x18, 32, 31, 43],
  ['KeyP', 0x13, 0x19, 33, 35, 44],
  ['KeyQ', 0x14, 0x10, 24, 12, 45],
  ['KeyR', 0x15, 0x13, 27, 15, 46],
  ['KeyS', 0x16, 0x1f, 39, 1, 47],
  ['KeyT', 0x17, 0x14, 28, 17, 48],
  ['KeyU', 0x18, 0x16, 30, 32, 49],
  ['KeyV', 0x19, 0x2f, 55, 9, 50],
  ['KeyW', 0x1a, 0x11, 25, 13, 51],
  ['KeyX', 0x1b, 0x2d, 53, 7, 52],
  ['KeyY', 0x1c, 0x15, 29, 16, 53],
  ['KeyZ', 0x1d, 0x2c, 52, 6, 54],
  ['Digit1', 0x1e, 0x2, 10, 18, 8],
  ['Digit2', 0x1f, 0x3, 11, 19, 9],
  ['Digit3', 0x20, 0x4, 12, 20, 10],
  ['Digit4', 0x21, 0x5, 13, 21, 11],
  ['Digit5', 0x22, 0x6, 14, 23, 12],
  ['Digit6', 0x23, 0x7, 15, 22, 13],
  ['Digit7', 0x24, 0x8, 16, 26, 14],
  ['Digit8', 0x25, 0x9, 17, 28, 15],
  ['Digit9', 0x26, 0xa, 18, 25, 16],
  ['Digit0', 0x27, 0xb, 19, 29, 7],
  ['Enter', 0x28, 0x1c, 36, 36, 66],
  ['Escape', 0x29, 0x1, 9, 53, 111],
  ['Backspace', 0x2a, 0xe, 22, 51, 67],
  ['Tab', 0x2b, 0xf, 23, 48, 61],
  ['Space', 0x2c, 0x39, 65, 49, 62],
  ['Minus', 0x2d, 0xc, 20, 27, 69],
  ['Equal', 0x2e, 0xd, 21, 24, 70],
  ['BracketLeft', 0x2f, 0x1a, 34, 33, 71],
  ['BracketRight', 0x30, 0x1b, 35, 30, 72],
  ['Backslash', 0x31, 0x2b, 51, 42, 73],
  ['Semicolon', 0x33, 0x27, 47, 41, 74],
  ['Quote', 0x34, 0x28, 48, 39, 75],
  ['Backquote', 0x35, 0x29, 49, 50, 75],
  ['Comma', 0x36, 0x33, 59, 43, 55],
  ['Period', 0x37, 0x34, 60, 47, 56],
  ['Slash', 0x38, 0x35, 61, 44, 76],
  ['CapsLock', 0x39, 0x3a, 66, 57, 115],
  ['F1', 0x3a, 0x3b, 67, 122, 131],
  ['F2', 0x3b, 0x3c, 68, 120, 132],
  ['F3', 0x3c, 0x3d, 69, 99, 133],
  ['F4', 0x3d, 0x3e, 70, 118, 134],
  ['F5', 0x3e, 0x3f, 71, 96, 135],
  ['F6', 0x3f, 0x40, 72, 97, 136],
  ['F7', 0x40, 0x41, 73, 98, 137],
  ['F8', 0x41, 0x42, 74, 100, 138],
  ['F9', 0x42, 0x43, 75, 101, 139],
  ['F10', 0x43, 0x44, 76, 109, 140],
  ['F11', 0x44, 0x57, 95, 103, 141],
  ['F12', 0x45, 0x58, 96, 111, 142],
  ['PrintScreen', 0x46, 0xe037, 107, undefined, 120],
  ['ScrollLock', 0x47, 0x46, 78, undefined, 116],
  ['Pause', 0x48, undefined, 127, undefined, 121],
  ['Insert', 0x49, 0xe052, 118, 114, 124],
  ['Home', 0x4a, 0xe047, 110, 115, 3],
  ['PageUp', 0x4b, 0xe049, 112, 116, 92],
  ['Delete', 0x4c, 0xe053, 119, 117, 112],
  ['End', 0x4d, 0xe04f, 115, 119, 123],
  ['PageDown', 0x4e, 0xe051, 117, 121, 93],
  ['ArrowRight', 0x4f, 0xe04d, 114, 124, 22],
  ['ArrowLeft', 0x50, 0xe04b, 113, 123, 21],
  ['ArrowDown', 0x51, 0xe050, 116, 125, 20],
  ['ArrowUp', 0x52, 0xe048, 111, 126, 19],
  ['NumLock', 0x53, 0x45, 77, 71, 143],
  ['NumpadDivide', 0x54, 0xe035, 106, 75, 154],
  ['NumpadMultiply', 0x55, 0x37, 63, 67, 155],
  ['NumpadSubtract', 0x56, 0x4a, 82, 78, 156],
  ['NumpadAdd', 0x57, 0x4e, 86, 69, 157],
  ['NumpadEnter', 0x58, 0xe01c, 104, 76, 160],
  ['Numpad1', 0x59, 0x4f, 87, 83, 145],
  ['Numpad2', 0x5a, 0x50, 88, 84, 146],
  ['Numpad3', 0x5b, 0x51, 89, 85, 147],
  ['Numpad4', 0x5c, 0x4b, 83, 86, 148],
  ['Numpad5', 0x5d, 0x4c, 84, 87, 149],
  ['Numpad6', 0x5e, 0x4d, 85, 88, 150],
  ['Numpad7', 0x5f, 0x47, 79, 89, 151],
  ['Numpad8', 0x60, 0x48, 80, 91, 152],
  ['Numpad9', 0x61, 0x49, 81, 92, 153],
  ['Numpad0', 0x62, 0x52, 90, 82, 144],
  ['NumpadDecimal', 0x63, 0x53, 91, 65, 158],
  ['IntlBackslash', 0x64, 0x56, 94, 10, undefined],
  ['ContextMenu', 0x65, 0xe05d, 135, 110, undefined],
  ['NumpadEqual', 0x67, 0x59, 125, 81, 161],
  ['F13', 0x68, 0x64, 191, 105, undefined],
  ['F14', 0x69, 0x65, 192, 107, undefined],
  ['F15', 0x6a, 0x66, 193, 113, undefined],
  ['F16', 0x6b, 0x67, 194, 106, undefined],
  ['F17', 0x6c, 0x68, 195, 64, undefined],
  ['F18', 0x6d, 0x69, 196, 79, undefined],
  ['F19', 0x6e, 0x6a, 197, 80, undefined],
  ['F20', 0x6f, 0x6b, 198, 90, undefined],
  ['F21', 0x70, 0x6c, 199, undefined, undefined],
  ['F22', 0x71, 0x6d, 200, undefined, undefined],
  ['F23', 0x72, 0x6e, 201, undefined, undefined],
  ['F24', 0x73, 0x76, 202, undefined, undefined],
  ['AudioVolumeMute', 0x7f, 0xe020, 121, 74, 164],
  ['AudioVolumeUp', 0x80, 0xe030, 123, 72, 24],
  ['AudioVolumeDown', 0x81, 0xe02e, 122, 73, 25],
  ['NumpadComma', 0x85, 0x7e, 129, 95, 159],
  ['IntlRo', 0x87, 0x73, 97, 94, undefined],
  ['IntlYen', 0x89, 0x7d, 132, 93, undefined],
  ['Convert', 0x8a, 0x79, 100, undefined, undefined],
  ['NonConvert', 0x8b, 0x7b, 102, undefined, undefined],
  ['Lang1', 0x90, 0xf2, 130, 104, undefined],
  ['Lang2', 0x91, 0xf1, 131, 102, undefined],
  ['Lang3', 0x92, 0x78, 98, undefined, undefined],
  ['Lang4', 0x93, 0x77, 99, undefined, undefined],
  ['Lang5', 0x94, 0x76, 93, undefined, undefined],
  ['ControlLeft', 0xe0, 0x1d, 37, 59, 113],
  ['ShiftLeft', 0xe1, 0x2a, 50, 56, 59],
  ['AltLeft', 0xe2, 0x38, 64, 58, 57],
  ['MetaLeft', 0xe3, 0xe05b, 133, 55, 117],
  ['ControlRight', 0xe4, 0xe01d, 105, 62, 114],
  ['ShiftRight', 0xe5, 0x36, 62, 60, 60],
  ['AltRight', 0xe6, 0xe038, 108, 61, 58],
  ['MetaRight', 0xe7, 0xe05c, 134, 54, undefined],
  ['KanaMode', undefined, 0x70, 101, undefined, 218],
];

const byDom = new Map(keyCodes.map((row) => [row[0], row]));
const byHid = new Map(keyCodes.filter((row) => row[1] !== undefined).map((row) => [row[1], row[0]]));

export function flutterKeyCode(usage: number): string {
  if (!Number.isInteger(usage) || usage < 0 || usage > 0x7ffff) return '';
  if (usage > 0xffff && (usage >>> 16) !== 7) return '';
  return byHid.get(usage & 0xffff) ?? '';
}

export function remoteKeyCode(platform: string, code: string): number | undefined {
  const codes = byDom.get(code);
  switch (platform) {
    case 'windows': return codes?.[2];
    case 'linux': return codes?.[3];
    case 'mac os': return codes?.[4];
    case 'android': return codes?.[5];
  }
}
