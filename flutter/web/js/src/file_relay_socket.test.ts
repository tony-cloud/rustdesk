import { cryptoReady, SessionCipher } from './crypto';
import { FileRelaySocket } from './file_relay_socket';
import { maxPendingSendBytes, SocketFailure } from './transport';

const url = new URL('wss://test.example/ws/relay');
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}

function fixture() {
  const opened = deferred<{ readable: ReadableStream<unknown>; writable: WritableStream<Uint8Array> }>();
  const closed = deferred<{ closeCode: number }>();
  const pull = jest.fn(() => new Promise<ReadableStreamReadResult<unknown>>(() => {}));
  const write = jest.fn(async (_packet: Uint8Array) => {});
  const close = jest.fn();
  const attempt = new AbortController();
  let openingSignal: AbortSignal | undefined;
  class Stream {
    readonly opened = opened.promise;
    readonly closed = closed.promise;
    readonly close = close;

    constructor(endpoint: string, options: { signal: AbortSignal }) {
      expect(endpoint).toBe(url.href);
      openingSignal = options.signal;
    }
  }
  const socket = new FileRelaySocket(url, attempt.signal, Stream);
  const connect = () => opened.resolve({
    readable: { getReader: () => ({ read: pull }) } as unknown as ReadableStream<unknown>,
    writable: { getWriter: () => ({ write }) } as unknown as WritableStream<Uint8Array>,
  });
  return { socket, connect, close, closed, pull, write, attempt, openingSignal };
}

function key() { return new Uint8Array(32).fill(3); }

test('the relay pulls only on read and skips encrypted keepalives without consuming a nonce', async () => {
  await cryptoReady();
  const { socket, connect, pull } = fixture();
  connect();
  await socket.ready;
  expect(pull).not.toHaveBeenCalled();
  pull.mockResolvedValueOnce({ done: false, value: Uint8Array.of(1, 2).buffer });
  await expect(socket.read()).resolves.toEqual(Uint8Array.of(1, 2));
  expect(pull).toHaveBeenCalledTimes(1);

  socket.setCipher(new SessionCipher(key()));
  const peer = new SessionCipher(key());
  const sealed = peer.seal(Uint8Array.of(3, 4));
  const frame = new Uint8Array(sealed.length + 5);
  frame.set(sealed, 3);
  pull.mockResolvedValueOnce({ done: false, value: new ArrayBuffer(0) });
  pull.mockResolvedValueOnce({ done: false, value: frame.subarray(3, 3 + sealed.length) });
  await expect(socket.read()).resolves.toEqual(Uint8Array.of(3, 4));
  expect(pull).toHaveBeenCalledTimes(3);
  socket.close();
});

test('the 18-second open and 35-second read deadlines settle native waits', async () => {
  await cryptoReady();
  jest.useFakeTimers();
  try {
    const opening = fixture();
    const timedOut = expect(opening.socket.ready).rejects.toThrow('Timed out connecting');
    await jest.advanceTimersByTimeAsync(18_000);
    await timedOut;
    expect(opening.openingSignal?.aborted).toBe(true);

    const { socket, connect, pull, close } = fixture();
    connect();
    await socket.ready;
    socket.setCipher(new SessionCipher(key()));
    const keepalive = deferred<ReadableStreamReadResult<unknown>>();
    pull.mockReturnValueOnce(keepalive.promise);
    const stalled = expect(socket.read(35_000)).rejects.toThrow('The remote side stopped responding');
    await jest.advanceTimersByTimeAsync(34_999);
    keepalive.resolve({ done: false, value: new Uint8Array() });
    await jest.advanceTimersByTimeAsync(1);
    await stalled;
    expect(pull).toHaveBeenCalledTimes(2);
    expect(close).toHaveBeenCalledTimes(1);
  } finally {
    jest.useRealTimers();
  }
});

test('aborting an opening relay and closing a pending read settle immediately', async () => {
  const opening = fixture();
  const aborted = expect(opening.socket.ready).rejects.toThrow('The session was closed');
  opening.attempt.abort();
  await aborted;
  expect(opening.openingSignal?.aborted).toBe(true);

  const { socket, connect, closed, close, pull } = fixture();
  connect();
  await socket.ready;
  const waiting = expect(socket.read()).rejects.toBeInstanceOf(SocketFailure);
  await expect(socket.read()).rejects.toThrow('Concurrent reads are unsupported');
  closed.reject(new Error('network failure'));
  await waiting;
  socket.close();
  expect(pull).toHaveBeenCalledTimes(1);
  expect(close).toHaveBeenCalledTimes(1);
});

test.each(['text frame', new ArrayBuffer(64 * 1024 * 1024 + 1)])('the relay rejects invalid binary input', async (value) => {
  const { socket, connect, pull } = fixture();
  connect();
  await socket.ready;
  pull.mockResolvedValueOnce({ done: false, value });
  await expect(socket.read()).rejects.toThrow('invalid WebSocket message');
});

test('writes stay ordered across cipher installation and count in-flight sealed bytes', async () => {
  await cryptoReady();
  const { socket, connect, write } = fixture();
  connect();
  await socket.ready;
  const first = deferred<void>();
  write.mockReturnValueOnce(first.promise);
  const handshake = Uint8Array.of(1);
  socket.send(handshake);
  handshake[0] = 255;
  socket.setCipher(new SessionCipher(key()));
  socket.send(Uint8Array.of(2, 3));
  socket.send(Uint8Array.of(4));
  expect(write.mock.calls).toEqual([[Uint8Array.of(1)]]);
  expect(socket.bufferedAmount).toBe(1 + 18 + 17);
  first.resolve(undefined);
  await flush();
  const peer = new SessionCipher(key());
  expect(write.mock.calls.slice(1).map(([data]) => peer.open(data))).toEqual([Uint8Array.of(2, 3), Uint8Array.of(4)]);
  expect(socket.bufferedAmount).toBe(0);
  socket.close();
});

test('a write failure or exceeding the send budget closes the relay with a single terminal error', async () => {
  const stalled = fixture();
  stalled.connect();
  await stalled.socket.ready;
  const first = deferred<void>();
  stalled.write.mockReturnValueOnce(first.promise);
  stalled.socket.send(new Uint8Array(maxPendingSendBytes));
  const capacity = expect(stalled.socket.read()).rejects.toThrow('cannot keep up');
  expect(stalled.socket.bufferedAmount).toBe(maxPendingSendBytes);
  expect(() => stalled.socket.send(Uint8Array.of(1))).toThrow('cannot keep up');
  await capacity;
  first.reject(new Error('late write error'));
  await flush();
  expect(stalled.close).toHaveBeenCalledTimes(1);
  expect(() => stalled.socket.send(Uint8Array.of(1))).toThrow('cannot keep up');

  const failed = fixture();
  failed.connect();
  await failed.socket.ready;
  const reading = expect(failed.socket.read()).rejects.toThrow('could not send a packet');
  failed.write.mockRejectedValueOnce(new Error('write failed'));
  failed.socket.send(Uint8Array.of(1));
  await reading;
  expect(failed.close).toHaveBeenCalledTimes(1);
  expect(failed.socket.bufferedAmount).toBe(0);
});
