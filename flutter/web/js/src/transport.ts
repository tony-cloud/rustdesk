import { SessionCipher } from './crypto';

const maxQueuedBytes = 64 * 1024 * 1024;
const maxQueuedPackets = 256;
export const maxPendingSendBytes = 8 * 1024 * 1024;
const handshakeTimeout = 18_000;

export class SocketFailure extends Error {}

interface PendingRead {
  resolve: (packet: Uint8Array) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

// Relay WebSockets use one binary WebSocket message per protobuf packet.
// Keep pending packets raw until read so installing the cipher after SignedId
// also covers data already delivered by the browser.
export class BinarySocket {
  private socket: WebSocket;
  private readQueue: Uint8Array[] = [];
  private queuedBytes = 0;
  private pending?: PendingRead;
  private cipher?: SessionCipher;
  private error?: Error;

  readonly ready: Promise<void>;

  constructor(url: URL, private signal: AbortSignal) {
    signal.throwIfAborted();
    this.socket = new WebSocket(url);
    this.socket.binaryType = 'arraybuffer';
    this.socket.addEventListener('message', (event: MessageEvent) => this.receive(event.data));
    this.socket.addEventListener('close', (event) => this.disconnect(event.code === 1000
      ? new Error('The connection was closed') : new SocketFailure('The connection was interrupted')));
    this.socket.addEventListener('error', () => this.disconnect(new SocketFailure(`Could not connect to ${url.origin}`)));
    signal.addEventListener('abort', this.abort, { once: true });
    this.ready = new Promise((resolve, reject) => {
      const finish = () => {
        clearTimeout(timer);
        this.socket.removeEventListener('open', onOpen);
        this.socket.removeEventListener('close', onClose);
        this.socket.removeEventListener('error', onClose);
      };
      const onOpen = () => { finish(); resolve(); };
      const onClose = () => { finish(); reject(this.error ?? new Error('The connection was closed')); };
      const timer = setTimeout(() => {
        this.disconnect(new SocketFailure(`Timed out connecting to ${url.origin}`));
        onClose();
      }, handshakeTimeout);
      this.socket.addEventListener('open', onOpen);
      this.socket.addEventListener('close', onClose);
      this.socket.addEventListener('error', onClose);
    });
  }

  setCipher(cipher: SessionCipher): void {
    if (this.error || this.cipher) {
      cipher.close();
      throw this.error ?? new Error('The session already has an encryption key');
    }
    this.cipher = cipher;
  }

  send(packet: Uint8Array): void {
    if (this.error) throw this.error;
    if (this.socket.readyState !== WebSocket.OPEN) throw new Error('The connection is unavailable');
    if (this.socket.bufferedAmount + packet.byteLength > maxPendingSendBytes) {
      this.disconnect(new SocketFailure('The connection cannot keep up with outgoing data'));
      throw this.error;
    }
    const data = this.cipher?.seal(packet) ?? packet;
    this.socket.send(data);
  }

  get bufferedAmount(): number { return this.socket.bufferedAmount; }

  async read(timeout = handshakeTimeout): Promise<Uint8Array> {
    if (this.error) throw this.error;
    const buffered = this.readQueue.shift();
    if (buffered) {
      this.queuedBytes -= buffered.length;
      return this.decode(buffered);
    }
    if (this.pending) throw new Error('Concurrent reads are unsupported');
    const raw = await new Promise<Uint8Array>((resolve, reject) => {
      const timer = setTimeout(() => this.disconnect(new SocketFailure('The remote side stopped responding')), timeout);
      this.pending = { resolve, reject, timer };
    });
    if (this.error) throw this.error;
    return this.decode(raw);
  }

  close(error = new Error('The session was closed')): void { this.disconnect(error); }

  private abort = () => this.disconnect(new Error('The session was closed'));

  private receive(data: unknown): void {
    if (this.error) return;
    if (!(data instanceof ArrayBuffer) || this.readQueue.length >= maxQueuedPackets || this.queuedBytes + data.byteLength > maxQueuedBytes) {
      this.disconnect(new Error('The server sent an invalid WebSocket message'));
      return;
    }
    // Empty frames are used for transport keepalives and do not advance the cipher.
    if (data.byteLength === 0 && this.cipher) return;
    const packet = new Uint8Array(data);
    const pending = this.pending;
    if (pending) {
      this.pending = undefined;
      clearTimeout(pending.timer);
      pending.resolve(packet);
    } else {
      this.readQueue.push(packet);
      this.queuedBytes += packet.length;
    }
  }

  private decode(packet: Uint8Array): Uint8Array {
    return this.cipher && packet.length > 0 ? this.cipher.open(packet) : packet;
  }

  private disconnect(error: Error): void {
    if (this.error) return;
    this.error = error;
    this.signal.removeEventListener('abort', this.abort);
    this.readQueue.length = 0;
    this.queuedBytes = 0;
    if (this.pending) {
      clearTimeout(this.pending.timer);
      this.pending.reject(error);
      this.pending = undefined;
    }
    this.cipher?.close();
    this.cipher = undefined;
    this.socket.close();
  }
}
