import { decompress } from './compression';
import { Clipboard as WireClipboard, ClipboardFormat, type Message } from './generated/message';
import { maxPendingSendBytes } from './transport';

const maxClipboardBytes = 16 * 1024 * 1024;
const maxClipboardPasteBytes = 4 * 1024 * 1024;
const clipboardEnvelopeBytes = 1024;

type SendPacket = (message: NonNullable<Message['union']>) => void;

export class BrowserClipboard {
  private readonly events = new AbortController();
  private epoch = 0;
  private notified = false;

  constructor(
    private browser: Window,
    private eligible: () => boolean,
    private localFocus: () => boolean,
    private pasteRemote: () => void,
    private queuedBytes: () => number,
    private send: SendPacket,
    private notify: (message: string) => void,
    private ownsTextInput: (target: EventTarget | null) => boolean = () => false,
  ) {
    browser.addEventListener('paste', this.paste, { capture: true, signal: this.events.signal });
  }

  close(): void {
    this.clear();
    this.events.abort();
  }

  clear(): void {
    ++this.epoch;
    this.notified = false;
  }

  async receive(clipboards: WireClipboard[]): Promise<void> {
    const clipboard = this.browser.navigator.clipboard;
    if (!this.eligible()) return;
    if (!clipboard) {
      this.fail('Clipboard access requires a secure context and browser permission');
      return;
    }
    const epoch = this.epoch;
    try {
      const items: Record<string, Blob> = {};
      const plain = clipboards.find((value) => value.format === ClipboardFormat.Text);
      const image = clipboards.find((value) => value.format === ClipboardFormat.ImagePng) ??
        clipboards.find((value) => value.format === ClipboardFormat.ImageRgba);
      if (plain) items['text/plain'] = new Blob([new Uint8Array(this.bytes(plain))], { type: 'text/plain' });
      if (image && typeof clipboard.write === 'function' && typeof ClipboardItem !== 'undefined') {
        items['image/png'] = await this.png(image);
      }
      if (epoch !== this.epoch || !this.eligible()) return;
      if (Object.keys(items).length === 0) return;
      if (items['image/png']) {
        await clipboard.write([new ClipboardItem(items)]);
      } else {
        const value = await items['text/plain'].text();
        if (epoch !== this.epoch || !this.eligible()) return;
        await clipboard.writeText(value);
      }
      this.notified = false;
    } catch {
      if (epoch === this.epoch) this.fail('Could not update the clipboard. Check this site’s clipboard permission.');
    }
  }

  allowsLocalPaste(): boolean {
    return this.eligible() && this.localFocus();
  }

  private paste = (event: ClipboardEvent): void => {
    if (!this.allowsLocalPaste() || !event.clipboardData) return;
    const target = event.target;
    if (!this.ownsTextInput(target) && target instanceof HTMLElement &&
      (target.isContentEditable || /^(?:INPUT|TEXTAREA|SELECT)$/.test(target.tagName))) return;
    const plain = event.clipboardData.getData('text/plain');
    const image = [...event.clipboardData.files].find((file) => file.type === 'image/png');
    if (!plain && !image) return;
    event.preventDefault();
    void this.sendPaste(plain, image);
  };

  private async sendPaste(plain: string, image?: File): Promise<void> {
    const epoch = this.epoch;
    try {
      const content = plain ? new TextEncoder().encode(plain) : new Uint8Array();
      const size = content.byteLength + (image?.size ?? 0);
      if (size > maxClipboardPasteBytes) throw new Error('Clipboard paste exceeds 4 MiB');
      const clipboards: WireClipboard[] = [];
      if (content.length) clipboards.push(WireClipboard.fromPartial({ content }));
      if (image) {
        clipboards.push(WireClipboard.fromPartial({ format: ClipboardFormat.ImagePng, content: new Uint8Array(await image.arrayBuffer()) }));
      }
      if (epoch !== this.epoch || !this.allowsLocalPaste()) return;
      if (size + this.queuedBytes() + clipboardEnvelopeBytes > maxPendingSendBytes) {
        throw new Error('The connection is busy. Try the clipboard paste again.');
      }
      if (clipboards.length === 1 && clipboards[0].format === ClipboardFormat.Text) {
        this.send({ $case: 'clipboard', value: clipboards[0] });
      } else if (clipboards.length) {
        this.send({ $case: 'multi_clipboards', value: { clipboards } });
      }
      if (clipboards.length) this.pasteRemote();
    } catch (error) {
      if (epoch === this.epoch) this.fail(error instanceof Error ? error.message : 'Could not send the clipboard');
    }
  }

  private bytes(item: WireClipboard): Uint8Array {
    if (item.content.length > maxClipboardBytes) throw new Error('Clipboard data is too large');
    return item.compress ? decompress(item.content, maxClipboardBytes) : item.content;
  }

  private async png(item: WireClipboard): Promise<Blob> {
    const bytes = this.bytes(item);
    if (item.format === ClipboardFormat.ImagePng) return new Blob([new Uint8Array(bytes)], { type: 'image/png' });
    const { width, height } = item;
    if (width <= 0 || height <= 0 || bytes.length !== width * height * 4) throw new Error('Invalid clipboard image dimensions');
    const canvas = this.browser.document.createElement('canvas');
    canvas.width = width;
    canvas.height = height;
    const context = canvas.getContext('2d');
    if (!context) throw new Error('Cannot convert clipboard image');
    context.putImageData(new ImageData(new Uint8ClampedArray(bytes), width, height), 0, 0);
    return new Promise((resolve, reject) => {
      canvas.toBlob((blob) => blob ? resolve(blob) : reject(new Error('Cannot convert clipboard image')), 'image/png');
    });
  }

  private fail(message: string): void {
    if (this.notified) return;
    this.notified = true;
    this.notify(message);
  }
}

interface PendingTerminalClipboard {
  supply: (blob: Blob) => void;
  cancel: (reason?: unknown) => void;
  result: Promise<boolean>;
  timer: ReturnType<typeof setTimeout>;
}

export class TerminalClipboard {
  private pending?: PendingTerminalClipboard;

  constructor(private browser: Window) {}

  prepare(): void {
    this.cancel();
    const clipboard = this.browser.navigator.clipboard;
    if (typeof clipboard?.write !== 'function' || typeof ClipboardItem === 'undefined') return;
    let supply!: (blob: Blob) => void;
    let cancel!: (reason?: unknown) => void;
    const item = new Promise<Blob>((resolve, reject) => { supply = resolve; cancel = reject; });
    void item.catch(() => undefined);
    const timer = setTimeout(() => this.cancel(), 10_000);
    const result = (async () => {
      try {
        await clipboard.write([new ClipboardItem({ 'text/plain': item })]);
        return true;
      } catch {
        return false;
      } finally {
        clearTimeout(timer);
        if (this.pending?.timer === timer) this.pending = undefined;
      }
    })();
    this.pending = { supply, cancel, result, timer };
  }

  finish(expectsReply: boolean): void {
    if (!expectsReply) this.cancel();
  }

  cancel(): void {
    const pending = this.pending;
    if (!pending) return;
    this.pending = undefined;
    clearTimeout(pending.timer);
    pending.cancel(new DOMException('Clipboard gesture ended', 'AbortError'));
  }

  async write(value: string, userInitiated: boolean): Promise<boolean> {
    if (!value || value.length > maxClipboardBytes) return false;
    const pending = this.pending;
    if (pending) {
      this.pending = undefined;
      clearTimeout(pending.timer);
      pending.supply(new Blob([value], { type: 'text/plain' }));
      return pending.result;
    }
    if (!userInitiated) return false;
    try {
      await this.browser.navigator.clipboard.writeText(value);
      return true;
    } catch {
      return false;
    }
  }
}
