import { BrowserClipboard } from './clipboard';
import { Clipboard as WireClipboard, ClipboardFormat } from './generated/message';

const text = WireClipboard.fromPartial({ content: new TextEncoder().encode('Olá 世界') });
const image = WireClipboard.fromPartial({ format: ClipboardFormat.ImagePng, content: new Uint8Array([1]) });

function fixture(api?: Partial<Clipboard>) {
  const browser = Object.assign(new EventTarget(), { navigator: { clipboard: api } });
  const send = jest.fn();
  const paste = jest.fn();
  const notify = jest.fn();
  let permitted = true;
  const clipboard = new BrowserClipboard(browser as unknown as Window, () => permitted, () => true,
    paste, () => 0, send, notify, () => true);
  return { browser, clipboard, send, paste, notify, revoke: () => { permitted = false; } };
}

test('a text-only clipboard receives Unicode and reports the unavailable image format', async () => {
  const writeText = jest.fn(async () => {});
  const { clipboard, notify } = fixture({ writeText });
  await clipboard.receive([image, text]);
  expect(writeText).toHaveBeenCalledWith('Olá 世界');
  expect(notify).toHaveBeenCalledWith('This browser cannot write clipboard images');
  clipboard.close();
});

test('the session reports unavailable and denied browser clipboard writes', async () => {
  const unavailable = fixture();
  await unavailable.clipboard.receive([text]);
  expect(unavailable.notify).toHaveBeenCalledWith('This browser cannot write to the clipboard on this page');
  unavailable.clipboard.close();

  const denied = fixture({ writeText: async () => { throw new DOMException('Denied', 'NotAllowedError'); } });
  await denied.clipboard.receive([text]);
  expect(denied.notify).toHaveBeenCalledWith(expect.stringContaining('clipboard permission'));
  denied.clipboard.close();
});

test('conversion cannot write after permission loss or send a paste after the session closes', async () => {
  const item = globalThis.ClipboardItem;
  globalThis.ClipboardItem = class {} as unknown as typeof ClipboardItem;
  try {
    const write = jest.fn(async () => {});
    const remote = fixture({ write });
    const receive = remote.clipboard.receive([image]);
    remote.revoke();
    await receive;
    expect(write).not.toHaveBeenCalled();
    remote.clipboard.close();
  } finally {
    globalThis.ClipboardItem = item;
  }

  const local = fixture();
  let finish!: (buffer: ArrayBuffer) => void;
  const bytes = new Promise<ArrayBuffer>((resolve) => { finish = resolve; });
  const file = { type: 'image/png', size: 1, arrayBuffer: () => bytes };
  const event = Object.assign(new Event('paste', { cancelable: true }), {
    clipboardData: { getData: () => '', files: [file] },
  });
  local.browser.dispatchEvent(event);
  await Promise.resolve();
  local.clipboard.close();
  finish(new Uint8Array([1]).buffer);
  await new Promise<void>((resolve) => setImmediate(resolve));
  expect(local.send).not.toHaveBeenCalled();
  expect(local.paste).not.toHaveBeenCalled();
});
