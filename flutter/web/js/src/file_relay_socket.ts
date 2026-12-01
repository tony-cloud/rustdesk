import type { SessionCipher } from './crypto';
import { maxPendingSendBytes, SocketFailure } from './transport';

const handshakeTimeout = 18_000;
const maxMessageBytes = 64 * 1024 * 1024;
const maxPendingMessages = 256;

export type FileRelayStream = new (url: string, options: { signal: AbortSignal }) => {
  opened: Promise<{ readable: ReadableStream<unknown>; writable: WritableStream<Uint8Array> }>;
  closed: Promise<{ closeCode: number }>;
  close(): void;
};

type PendingRead = {
  resolve: (packet: Uint8Array) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
};

export class FileRelaySocket {
  readonly ready: Promise<void>;
  private readonly opening = new AbortController();
  private readonly socket: InstanceType<FileRelayStream>;
  private rejectReady?: (error: Error) => void;
  private openTimer?: ReturnType<typeof setTimeout>;
  private reader?: ReadableStreamDefaultReader<unknown>;
  private writer?: WritableStreamDefaultWriter<Uint8Array>;
  private pending?: PendingRead;
  private cipher?: SessionCipher;
  private error?: Error;
  private readonly outgoing: Uint8Array[] = [];
  private pendingBytes = 0;
  private writing = false;

  constructor(url: URL, private signal: AbortSignal, Stream: FileRelayStream) {
    signal.throwIfAborted();
    this.socket = new Stream(url.href, { signal: this.opening.signal });
    this.ready = new Promise((resolve, reject) => {
      this.rejectReady = reject;
      this.openTimer = setTimeout(() => this.close(new SocketFailure(`Timed out connecting to ${url.origin}`)), handshakeTimeout);
      void this.socket.opened.then(({ readable, writable }) => {
        if (this.error) return;
        this.reader = readable.getReader();
        this.writer = writable.getWriter();
        clearTimeout(this.openTimer);
        this.rejectReady = undefined;
        resolve();
      }).catch(() => this.close(new SocketFailure(`Could not connect to ${url.origin}`)));
    });
    void this.socket.closed.then(({ closeCode }) => this.close(closeCode === 1000
      ? new Error('The connection was closed') : new SocketFailure('The connection was interrupted')),
    () => this.close(new SocketFailure('The connection was interrupted')));
    signal.addEventListener('abort', this.abort, { once: true });
  }

  get isOpen(): boolean { return !!this.reader && !this.error; }
  get bufferedAmount(): number { return this.pendingBytes; }

  setCipher(cipher: SessionCipher): void {
    if (this.error || this.cipher) {
      cipher.close();
      throw this.error ?? new Error('The session already has an encryption key');
    }
    this.cipher = cipher;
  }

  read(timeout = handshakeTimeout): Promise<Uint8Array> {
    if (this.error) return Promise.reject(this.error);
    const reader = this.reader;
    if (!reader) return Promise.reject(new Error('The connection is unavailable'));
    if (this.pending) return Promise.reject(new Error('Concurrent reads are unsupported'));
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => this.close(new SocketFailure('The remote side stopped responding')), timeout);
      const pending = { resolve, reject, timer };
      this.pending = pending;
      void this.pull(reader, pending);
    });
  }

  private async pull(reader: ReadableStreamDefaultReader<unknown>, pending: PendingRead): Promise<void> {
    try {
      for (;;) {
        const { value, done } = await reader.read().catch(() => {
          throw new SocketFailure('The connection was interrupted');
        });
        if (this.pending !== pending) return;
        if (done) {
          this.close(new Error('The connection was closed'));
          return;
        }
        const packet = value instanceof ArrayBuffer ? new Uint8Array(value) : value;
        if (!(packet instanceof Uint8Array) || packet.byteLength > maxMessageBytes) {
          this.close(new Error('The server sent an invalid WebSocket message'));
          return;
        }
        // Encrypted transport keepalives do not consume a nonce or renew the read deadline.
        if (!packet.byteLength && this.cipher) continue;
        const data = this.cipher?.open(packet) ?? packet;
        clearTimeout(pending.timer);
        this.pending = undefined;
        pending.resolve(data);
        return;
      }
    } catch (error) {
      if (this.pending === pending) {
        this.close(error instanceof Error ? error : new SocketFailure('The connection was interrupted'));
      }
    }
  }

  send(packet: Uint8Array): void {
    if (this.error) throw this.error;
    const writer = this.writer;
    if (!writer) throw new Error('The connection is unavailable');
    this.checkSendCapacity(packet.byteLength);
    const data = this.cipher?.seal(packet) ?? new Uint8Array(packet);
    this.checkSendCapacity(data.byteLength);
    this.pendingBytes += data.byteLength;
    this.outgoing.push(data);
    if (this.writing) return;
    this.writing = true;
    void this.flush(writer);
  }

  private checkSendCapacity(bytes: number): void {
    if (this.outgoing.length < maxPendingMessages && bytes <= maxPendingSendBytes - this.pendingBytes) return;
    const error = new SocketFailure('The connection cannot keep up with outgoing data');
    this.close(error);
    throw error;
  }

  private async flush(writer: WritableStreamDefaultWriter<Uint8Array>): Promise<void> {
    try {
      for (let packet = this.outgoing.shift(); packet; packet = this.outgoing.shift()) {
        await writer.write(packet);
        if (this.error) return;
        this.pendingBytes -= packet.byteLength;
      }
    } catch {
      this.close(new SocketFailure('The connection could not send a packet'));
    } finally {
      this.writing = false;
    }
  }

  close(error = new Error('The session was closed')): void {
    if (this.error) return;
    this.error = error;
    this.signal.removeEventListener('abort', this.abort);
    clearTimeout(this.openTimer);
    this.rejectReady?.(error);
    this.rejectReady = undefined;
    if (this.pending) {
      clearTimeout(this.pending.timer);
      this.pending.reject(error);
      this.pending = undefined;
    }
    this.outgoing.length = 0;
    this.pendingBytes = 0;
    this.cipher?.close();
    this.cipher = undefined;
    if (this.reader) this.socket.close();
    else this.opening.abort();
  }

  private abort = () => this.close();
}
