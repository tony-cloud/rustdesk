import { decompress } from './compression';
import { Clipboard as WireClipboard, ClipboardFormat, type Message } from './generated/message';
import { maxPendingSendBytes } from './transport';

const maxClipboardBytes = 16 * 1024 * 1024;
const maxClipboardPasteBytes = 4 * 1024 * 1024;
const clipboardEnvelopeBytes = 1024;
const writeDenied = 'Could not update the clipboard. Check this site’s clipboard permission.';

type SendPacket = (message: NonNullable<Message['union']>) => void;

export class BrowserClipboard {
  private readonly events = new AbortController();
  private epoch = 0;
  private notice?: string;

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
    this.notice = undefined;
  }

  async receive(clipboards: WireClipboard[]): Promise<void> {
    if (!clipboards.length || !this.eligible()) return;
    const clipboard = this.browser.navigator.clipboard;
    if (!clipboard) {
      this.fail('This browser cannot write to the clipboard on this page');
      return;
    }
    const epoch = this.epoch;
    const current = () => epoch === this.epoch && this.eligible();
    const text = clipboards.find((value) => value.format === ClipboardFormat.Text);
    const image = clipboards.find((value) => value.format === ClipboardFormat.ImagePng) ??
      clipboards.find((value) => value.format === ClipboardFormat.ImageRgba);
    const canWriteItems = typeof clipboard.write === 'function' && typeof ClipboardItem !== 'undefined';
    let plain: string | undefined;
    if (text) {
      try {
        plain = new TextDecoder('utf-8', { fatal: true }).decode(this.bytes(text));
      } catch {
        this.fail('Could not convert the remote clipboard text');
        if (!image) return;
      }
    }
    let imageError: string | undefined;
    if (image && canWriteItems) {
      let png: Blob | undefined;
      try {
        png = await this.png(image);
      } catch {
        imageError = 'Could not convert the remote clipboard image';
      }
      if (!current()) return;
      if (png) {
        const items: Record<string, Blob> = { 'image/png': png };
        if (plain !== undefined) items['text/plain'] = new Blob([plain], { type: 'text/plain' });
        try {
          await clipboard.write([new ClipboardItem(items)]);
          if (current()) this.notice = undefined;
          return;
        } catch {
          imageError = 'Could not write the clipboard image. Check this site’s clipboard permission.';
        }
      }
    } else if (image) {
      imageError = 'This browser cannot write clipboard images';
    }
    if (!current()) return;
    if (plain === undefined || (typeof clipboard.writeText !== 'function' && !canWriteItems)) {
      this.fail(imageError ?? 'This browser cannot write the remote clipboard format');
      return;
    }
    try {
      if (typeof clipboard.writeText === 'function') await clipboard.writeText(plain);
      else await clipboard.write([new ClipboardItem({ 'text/plain': new Blob([plain], { type: 'text/plain' }) })]);
      if (!current()) return;
      if (imageError) this.fail(imageError);
      else this.notice = undefined;
    } catch {
      if (current()) this.fail(writeDenied);
    }
  }

  allowsLocalPaste(): boolean {
    return this.eligible() && this.localFocus();
  }

  private paste = (event: ClipboardEvent): void => {
    if (event.defaultPrevented || !this.allowsLocalPaste()) return;
    const target = event.target;
    if (!this.ownsTextInput(target) && target instanceof HTMLElement &&
      (target.isContentEditable || /^(?:INPUT|TEXTAREA|SELECT)$/.test(target.tagName))) return;
    event.preventDefault();
    if (!event.clipboardData) {
      this.fail('This browser did not provide clipboard data for paste');
      return;
    }
    const plain = event.clipboardData.getData('text/plain');
    const files = Array.from(event.clipboardData.files);
    const image = files.find((file) => file.type === 'image/png') ?? files.find((file) => file.type.startsWith('image/'));
    if (!plain && !image) {
      this.fail('The clipboard has no supported text or image to paste');
      return;
    }
    void this.sendPaste(plain, image);
  };

  private async sendPaste(plain: string, image?: File): Promise<void> {
    const epoch = this.epoch;
    const current = () => epoch === this.epoch && this.allowsLocalPaste();
    try {
      const content = plain ? new TextEncoder().encode(plain) : new Uint8Array();
      if (content.byteLength > maxClipboardPasteBytes) throw new Error('Clipboard paste exceeds 4 MiB');
      const clipboards: WireClipboard[] = [];
      if (content.length) clipboards.push(WireClipboard.fromPartial({ content }));
      let imageError: string | undefined;
      let size = content.byteLength;
      if (image) {
        try {
          if (size + image.size > maxClipboardPasteBytes) throw new Error('Clipboard paste exceeds 4 MiB');
          const png = await this.localPng(image);
          if (!current()) return;
          if (size + png.size > maxClipboardPasteBytes) throw new Error('Clipboard paste exceeds 4 MiB');
          const bytes = new Uint8Array(await png.arrayBuffer());
          clipboards.push(WireClipboard.fromPartial({ format: ClipboardFormat.ImagePng, content: bytes }));
          size += bytes.byteLength;
        } catch (error) {
          imageError = error instanceof Error ? error.message : 'Could not convert the local clipboard image';
        }
      }
      if (!current()) return;
      if (imageError) this.fail(imageError);
      else this.notice = undefined;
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
      if (current()) this.fail(error instanceof Error ? error.message : 'Could not send the clipboard');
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
    return this.canvasPng(canvas);
  }

  private async localPng(image: File): Promise<Blob> {
    if (image.type === 'image/png') return image;
    if (typeof this.browser.createImageBitmap !== 'function') throw new Error('This browser cannot convert the clipboard image');
    const bitmap = await this.browser.createImageBitmap(image).catch(() => {
      throw new Error('Could not convert the local clipboard image');
    });
    try {
      if (bitmap.width * bitmap.height * 4 > maxClipboardBytes) throw new Error('Clipboard image is too large');
      const canvas = this.browser.document.createElement('canvas');
      canvas.width = bitmap.width;
      canvas.height = bitmap.height;
      const context = canvas.getContext('2d');
      if (!context) throw new Error('Could not convert the local clipboard image');
      context.drawImage(bitmap, 0, 0);
      return this.canvasPng(canvas);
    } finally {
      bitmap.close();
    }
  }

  private canvasPng(canvas: HTMLCanvasElement): Promise<Blob> {
    return new Promise((resolve, reject) => {
      canvas.toBlob((blob) => blob ? resolve(blob) : reject(new Error('Cannot convert clipboard image')), 'image/png');
    });
  }

  private fail(message: string): void {
    if (this.notice === message) return;
    this.notice = message;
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
