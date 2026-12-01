import { BrowserFiles, type StreamingDownloadSlot } from './files';
import { FileEntry, FileTransferDigest, FileType, Message, type FileAction, type FileResponse } from './generated/message';

const path = '/remote/file.bin';
const owner = { current: () => true, canCancel: () => true, uiCurrent: () => true, canStream: () => true };
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

function pending() {
  let resolve!: () => void;
  const promise = new Promise<void>((resolvePromise) => { resolve = resolvePromise; });
  return { promise, resolve };
}

function setup(withPicker = true, canStream = true) {
  const writer = {
    write: jest.fn(async (_data: Uint8Array) => {}),
    close: jest.fn(async () => {}),
    abort: jest.fn(async () => {}),
  };
  const createWritable = jest.fn(async () => writer);
  const picker = jest.fn(async () => ({ createWritable }));
  const browser = {
    isSecureContext: true,
    navigator: { userActivation: { isActive: true } },
    FileSystemFileHandle: { prototype: { createWritable } },
    top: undefined as unknown,
    showSaveFilePicker: withPicker ? picker : undefined,
  };
  browser.top = browser;
  const send = jest.fn();
  const emit = jest.fn();
  const files = new BrowserFiles(browser as unknown as Window, send, () => 0, emit);
  const slot: StreamingDownloadSlot = {};
  const reply = (response: NonNullable<FileResponse['union']>) =>
    files.receive(Message.fromPartial({ union: { $case: 'file_response', value: { union: response } } }));
  const header = (id: number, size: number) => reply({
    $case: 'dir', value: { id, path, entries: [FileEntry.fromPartial({ size: BigInt(size), entry_type: FileType.File })] },
  });
  const block = (id: number, data: Uint8Array, compressed = false) => reply({
    $case: 'block', value: { id, data, compressed, file_num: 0, blk_id: 0 },
  });
  const done = (id: number) => reply({ $case: 'done', value: { id, file_num: 1 } });
  const advertise = (enabled: boolean) => reply({ $case: 'windowed_read_supported', value: enabled });
  const start = (id: number, size: number, scopeCurrent: boolean | (() => boolean) = true) =>
    files.startSingleDownload({ id, path, name: 'file.bin', listed_size: String(size), include_hidden: true },
      slot, { ...owner, canStream: () => canStream, current: typeof scopeCurrent === 'function' ? scopeCurrent : () => scopeCurrent });
  return { writer, createWritable, picker, send, emit, files, reply, header, block, done, advertise, start };
}

const wireAction = (union: NonNullable<FileAction['union']>) =>
  ({ $case: 'file_action', value: { union } });

test('single-file download opens the picker immediately and finishes after ordered writes and close', async () => {
  const { writer, createWritable, picker, send, emit, files, reply, header, block, done, start } = setup();
  const heldWrite = pending();
  const heldClose = pending();
  writer.write.mockReturnValueOnce(heldWrite.promise);
  writer.close.mockReturnValueOnce(heldClose.promise);
  expect(start(1, 6)).toBe(true);
  expect(picker).toHaveBeenCalledWith({ suggestedName: 'file.bin' });
  expect(send).not.toHaveBeenCalled();
  await flush();
  expect(createWritable).toHaveBeenCalledWith({ keepExistingData: false, mode: 'exclusive' });
  expect(send).toHaveBeenLastCalledWith({
    $case: 'file_action', value: { union: { $case: 'send', value: { id: 1, path, include_hidden: true, file_num: 0, file_type: 0 } } },
  });
  header(1, 6);
  reply({ $case: 'digest', value: FileTransferDigest.fromPartial({ id: 1, file_size: 6n }) });
  expect(send).toHaveBeenLastCalledWith({ $case: 'file_action', value: { union: {
    $case: 'send_confirm', value: { id: 1, file_num: 0, union: { $case: 'offset_blk', value: 0 } },
  } } });
  const compressed = Uint8Array.of(0x28, 0xb5, 0x2f, 0xfd, 0x20, 4, 0x21, 0, 0, 1, 2, 3, 4);
  const packet = new Uint8Array(1024);
  packet.set([5, 6], 500);
  block(1, compressed, true);
  block(1, packet.subarray(500, 502));
  packet.fill(255);
  block(1, new Uint8Array());
  done(1);
  expect(writer.write.mock.calls).toEqual([[Uint8Array.of(1, 2, 3, 4)]]);
  expect(emit.mock.calls.map(([name]) => name)).toEqual(['file_dir']);
  expect(writer.close).not.toHaveBeenCalled();
  heldWrite.resolve();
  await flush();
  expect(writer.write.mock.calls).toEqual([[Uint8Array.of(1, 2, 3, 4)], [Uint8Array.of(5, 6)]]);
  expect(writer.write.mock.calls[1][0].buffer.byteLength).toBe(2);
  expect(emit.mock.calls.filter(([name]) => name === 'job_progress').map(([, value]) => value.finished_size)).toEqual([4, 6]);
  expect(writer.close).toHaveBeenCalledTimes(1);
  expect(files.waitForDownloadCapacity()).toBeUndefined();
  expect(emit).not.toHaveBeenCalledWith('job_done', expect.anything());
  heldClose.resolve();
  await flush();
  expect(emit).toHaveBeenLastCalledWith('job_done', { id: 1, file_num: 1 });
});

test.each([[128 * 1024, 32], [1, 64]])('overload counts the write in flight when admitting blocks of %i bytes', async (size, capacity) => {
  const { writer, picker, send, emit, files, reply, header, block, done, start } = setup();
  const heldWrite = pending();
  writer.write.mockReturnValueOnce(heldWrite.promise);
  start(1, size * (capacity + 1));
  await flush();
  header(1, size * (capacity + 1));
  const bytes = new Uint8Array(size);
  for (let i = 0; i < capacity; i++) block(1, bytes);
  const ready = files.waitForDownloadCapacity();
  expect(ready).toBeInstanceOf(Promise);
  expect(files.waitForDownloadCapacity()).toBe(ready);
  expect(emit).not.toHaveBeenCalledWith('job_error', expect.anything());
  block(1, bytes);
  await ready;
  expect(send).toHaveBeenLastCalledWith({ $case: 'file_action', value: { union: { $case: 'cancel', value: { id: 1 } } } });
  expect(writer.write).toHaveBeenCalledTimes(1);
  expect(writer.abort).toHaveBeenCalledTimes(1);
  expect(emit).toHaveBeenLastCalledWith('job_error', {
    id: 1, file_num: -1, err: 'The destination could not keep up with the download',
  });
  expect(emit).toHaveBeenCalledWith('toast', {
    type: 'error', text: 'The destination could not keep up with the download',
  });
  expect(files.cancelStream(1)).toBe(true);
  done(1);
  reply({ $case: 'error', value: { id: 1, file_num: 0, error: 'late error' } });
  expect(send).toHaveBeenCalledTimes(2);
  expect(emit).toHaveBeenCalledTimes(3);
  start(2, 0);
  expect(picker).toHaveBeenCalledTimes(1);
  heldWrite.resolve();
  await flush();
  expect(writer.close).not.toHaveBeenCalled();
  expect(emit).not.toHaveBeenCalledWith('job_done', { id: 1, file_num: 1 });
  start(3, 0);
  await flush();
  header(3, 0);
  block(3, new Uint8Array());
  done(3);
  await flush();
  expect(emit).toHaveBeenLastCalledWith('job_done', { id: 3, file_num: 1 });
});

test('only the live stream forwards the one-way file transfer policy key', async () => {
  const { writer, files, emit, reply, start } = setup();
  start(1, 0);
  await flush();
  const denied = (id: number) => reply({ $case: 'error', value: { id, file_num: 0, error: 'one-way-file-transfer-tip' } });
  denied(1);
  expect(emit).toHaveBeenCalledTimes(1);
  expect(emit).toHaveBeenCalledWith('job_error', { id: 1, file_num: -1, err: 'one-way-file-transfer-tip' });
  await flush();
  start(2, 0);
  await flush();
  files.retireStream(false);
  denied(2);
  expect(writer.abort).toHaveBeenCalledTimes(2);
  expect(emit).toHaveBeenCalledTimes(1);
});

test('a browser without the picker uses the existing aggregate buffered limit', () => {
  const { picker, writer, send, emit, files, header, start } = setup(false);
  const mib = 1024 * 1024;
  expect(start(1, 72 * mib)).toBe(true);
  expect(files.cancelStream(1)).toBe(false);
  header(1, 72 * mib);
  expect(start(2, 64 * mib)).toBe(true);
  header(2, 64 * mib);
  expect(send).toHaveBeenLastCalledWith({ $case: 'file_action', value: { union: { $case: 'cancel', value: { id: 2 } } } });
  expect(emit).toHaveBeenLastCalledWith('job_error', { id: 2, file_num: -1, err: 'Browser downloads are limited to 128 MiB' });
  expect(start(3, 56 * mib)).toBe(true);
  header(3, 56 * mib);
  expect(emit).toHaveBeenLastCalledWith('file_dir', expect.objectContaining({
    value: expect.objectContaining({ id: 3 }),
  }));
  const name = 'file-\u202e.bin';
  expect(files.startSingleDownload({ id: 4, path: `/remote/${name}`, name, listed_size: '9007199254740992' }, {}, owner)).toBe(true);
  expect(send).toHaveBeenCalledTimes(4);
  expect(emit).toHaveBeenLastCalledWith('job_error', {
    id: 4, file_num: -1, err: 'Browser downloads are limited to 128 MiB for this connection',
  });
  expect(picker).not.toHaveBeenCalled();
  expect(writer.write).not.toHaveBeenCalled();
});

test('an ineligible relay preserves capped downloads after the account changes', () => {
  const { picker, send, emit, start } = setup(true, false);
  expect(start(1, 128 * 1024 * 1024 + 1, false)).toBe(true);
  expect(send).not.toHaveBeenCalled();
  expect(picker).not.toHaveBeenCalled();
  expect(emit).toHaveBeenLastCalledWith('job_error', {
    id: 1, file_num: -1, err: 'Browser downloads are limited to 128 MiB for this connection',
  });
  expect(start(2, 128 * 1024 * 1024, false)).toBe(true);
  expect(send).toHaveBeenCalledTimes(1);
  expect(picker).not.toHaveBeenCalled();
});

test('an eligible relay requires the account captured by the file session before opening the picker', () => {
  const { picker, send, start } = setup();
  expect(start(1, 1, false)).toBe(false);
  expect(picker).not.toHaveBeenCalled();
  expect(send).not.toHaveBeenCalled();
});

test('a stalled write holds pulls until room for a full block and then drains in order', async () => {
  const { writer, files, emit, header, block, done, start } = setup();
  const first = pending();
  const second = pending();
  writer.write.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
  const size = 128 * 1024;
  start(1, 32 * size);
  await flush();
  header(1, 32 * size);
  block(1, Uint8Array.of(0));
  const bytes = new Uint8Array(size);
  for (let i = 1; i <= 30; i++) {
    bytes[0] = i;
    block(1, bytes);
  }
  bytes[0] = 31;
  block(1, bytes.subarray(0, size - 1));
  expect(files.waitForDownloadCapacity()).toBeUndefined();
  bytes[0] = 32;
  block(1, bytes);
  const full = files.waitForDownloadCapacity();
  expect(full).toBeInstanceOf(Promise);
  expect(writer.write).toHaveBeenCalledTimes(1);
  first.resolve();
  await flush();
  expect(files.waitForDownloadCapacity()).toBe(full);
  expect(writer.write).toHaveBeenCalledTimes(2);
  second.resolve();
  await full;
  done(1);
  await flush();
  expect(writer.write.mock.calls.map(([data]) => data[0])).toEqual(Array.from({ length: 33 }, (_, index) => index));
  expect(emit).toHaveBeenLastCalledWith('job_done', { id: 1, file_num: 1 });
});

test.each(['cancel', 'account or permission change', 'attempt reset', 'disk timeout'])(
  '%s wakes a full download and suppresses late completion', async (retirement) => {
    const { writer, files, send, emit, header, block, done, start } = setup();
    const stalled = pending();
    writer.write.mockReturnValueOnce(stalled.promise);
    const size = 128 * 1024;
    start(1, 32 * size);
    await flush();
    jest.useFakeTimers();
    try {
      header(1, 32 * size);
      const bytes = new Uint8Array(size);
      for (let i = 0; i < 32; i++) block(1, bytes);
      const full = files.waitForDownloadCapacity();
      expect(full).toBeInstanceOf(Promise);
      switch (retirement) {
        case 'cancel': files.cancelStream(1); break;
        case 'account or permission change': files.retireStream(); break;
        case 'attempt reset': files.clear(); break;
        case 'disk timeout': jest.advanceTimersByTime(30_000); break;
      }
      await full;
    } finally {
      jest.useRealTimers();
    }
    expect(files.waitForDownloadCapacity()).toBeUndefined();
    expect(writer.abort).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledTimes(2);
    stalled.resolve();
    if (retirement !== 'attempt reset') done(1);
    await flush();
    expect(emit).not.toHaveBeenCalledWith('job_done', expect.anything());
  });

test('an empty windowed file is saved from offset zero and completes after closing', async () => {
  const { writer, send, emit, header, block, done, advertise, start } = setup(true, false);
  const heldClose = pending();
  writer.close.mockReturnValueOnce(heldClose.promise);
  advertise(true);
  expect(start(1, 0)).toBe(true);
  await flush();
  header(1, 0);
  expect(send).toHaveBeenLastCalledWith(wireAction({ $case: 'next_read_window', value: { id: 1, written_blocks: 0n } }));
  block(1, new Uint8Array());
  done(1);
  expect(writer.write).not.toHaveBeenCalled();
  expect(writer.close).toHaveBeenCalledTimes(1);
  expect(emit).not.toHaveBeenCalledWith('job_done', expect.anything());
  heldClose.resolve();
  await flush();
  expect(emit).toHaveBeenLastCalledWith('job_done', { id: 1, file_num: 1 });
});

test.each(['before header', 'outside credit', 'oversized', 'empty compressed'])(
  'a windowed block %s is rejected before decompression', async (violation) => {
    const { writer, send, emit, header, block, advertise, start } = setup(true, false);
    const held = pending();
    writer.write.mockReturnValueOnce(held.promise);
    advertise(true);
    start(1, 33);
    await flush();
    if (violation !== 'before header') header(1, 33);
    if (violation === 'outside credit') {
      for (let i = 0; i < 32; i++) block(1, Uint8Array.of(i));
    }
    const size = violation === 'oversized' ? 128 * 1024 + 1 : violation === 'empty compressed' ? 0 : 1;
    block(1, new Uint8Array(size), true);
    expect(send).toHaveBeenLastCalledWith(wireAction({ $case: 'cancel', value: { id: 1 } }));
    expect(emit).toHaveBeenCalledWith('job_error', {
      id: 1, file_num: -1, err: violation === 'outside credit'
        ? 'The remote computer sent a block outside its download window'
        : 'The remote computer sent an invalid download block',
    });
    expect(writer.write).toHaveBeenCalledTimes(violation === 'outside credit' ? 1 : 0);
    expect(writer.abort).toHaveBeenCalledTimes(1);
    held.resolve();
    await flush();
    expect(writer.close).not.toHaveBeenCalled();
  });

test.each(['cancel', 'account change', 'permission withdrawal', 'capability withdrawal', 'attempt reset'])(
  '%s prevents another grant and suppresses late completion', async (retirement) => {
    const { writer, files, send, emit, header, block, done, advertise, start } = setup(true, false);
    const held = pending();
    writer.write.mockReturnValueOnce(held.promise);
    let accountCurrent = true;
    advertise(true);
    start(1, 32, () => accountCurrent);
    await flush();
    header(1, 32);
    for (let i = 0; i < 32; i++) block(1, Uint8Array.of(i));
    switch (retirement) {
      case 'cancel': files.cancelStream(1); break;
      case 'account change': accountCurrent = false; break;
      case 'permission withdrawal': files.revokeFilePermission(); break;
      case 'capability withdrawal': advertise(false); break;
      case 'attempt reset': files.clear(); break;
    }
    held.resolve();
    await flush();
    if (retirement !== 'attempt reset') done(1);
    expect(send).toHaveBeenCalledTimes(3);
    expect(send).toHaveBeenLastCalledWith(wireAction({ $case: 'cancel', value: { id: 1 } }));
    expect(writer.abort).toHaveBeenCalledTimes(1);
    expect(writer.close).not.toHaveBeenCalled();
    expect(emit).not.toHaveBeenCalledWith('job_done', expect.anything());
  });

test.each(['header', 'block', 'done'])('a windowed download times out waiting for %s', async (response) => {
  const { writer, send, emit, reply, header, block, advertise, start } = setup(true, false);
  jest.useFakeTimers({ doNotFake: ['setImmediate'] });
  try {
    advertise(true);
    start(1, 0);
    await flush();
    if (response !== 'header') header(1, 0);
    if (response === 'done') block(1, new Uint8Array());
    jest.advanceTimersByTime(29_999);
    reply({ $case: 'dir', value: { id: -1, path: '/other', entries: [] } });
    advertise(true);
    jest.advanceTimersByTime(1);
    expect(send).toHaveBeenLastCalledWith(wireAction({ $case: 'cancel', value: { id: 1 } }));
    expect(emit).toHaveBeenCalledWith('job_error', {
      id: 1, file_num: -1, err: 'The remote computer stopped sending the download',
    });
    expect(writer.abort).toHaveBeenCalledTimes(1);
  } finally {
    jest.useRealTimers();
  }
});

test('windowed downloads require a picker and increasing int32 IDs for the live attempt', async () => {
  const noPicker = setup(false, false);
  noPicker.advertise(true);
  expect(noPicker.start(1, 128 * 1024 * 1024 + 1)).toBe(true);
  expect(noPicker.picker).not.toHaveBeenCalled();
  expect(noPicker.send).not.toHaveBeenCalled();
  expect(noPicker.start(2, 1, false)).toBe(true);
  expect(noPicker.send).toHaveBeenLastCalledWith(wireAction({
    $case: 'send', value: { id: 2, path, file_num: 0, file_type: 0, include_hidden: true },
  }));

  const { picker, send, files, advertise, start } = setup(true, false);
  advertise(true);
  expect(() => start(0x80000000, 1)).toThrow('Invalid transfer ID');
  expect(picker).not.toHaveBeenCalled();
  expect(start(8, 1)).toBe(true);
  await flush();
  files.cancelStream(8);
  await flush();
  expect(start(7, 1)).toBe(false);
  expect(picker).toHaveBeenCalledTimes(1);
  files.clear();
  expect(start(9, 1)).toBe(true);
  expect(picker).toHaveBeenCalledTimes(1);
  expect(send).toHaveBeenLastCalledWith(wireAction({
    $case: 'send', value: { id: 9, path, file_num: 0, file_type: 0, include_hidden: true },
  }));
});
