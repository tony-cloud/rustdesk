import { unzipSync } from 'fflate';
import { cryptoReady } from './crypto';
import { CursorShapes } from './cursors';
import { BrowserFiles } from './files';
import { CursorData, FileResponse, FileType, Message, TerminalResponse } from './generated/message';
import { BrowserTerminal } from './terminal';

test('a compressed cursor is delivered and replayed with its entire decimal ID', () => {
  const onCursorData = jest.fn();
  const shapes = new CursorShapes({ onCursorData } as unknown as Window, jest.fn());
  const colors = Uint8Array.from([0x28, 0xb5, 0x2f, 0xfd, 0x20, 4, 0x21, 0, 0, 100, 150, 200, 255]);
  const id = 18_446_744_073_709_551_615n;
  shapes.add(CursorData.fromPartial({ id, width: 1, height: 1, colors }));
  expect(onCursorData).toHaveBeenCalledWith(String(id), 0, 0, 1, 1, new Uint8Array([100, 150, 200, 255]));
  const reply = jest.fn();
  shapes.get(String(id), reply);
  expect(reply).toHaveBeenCalledWith(0, 0, 1, 1, new Uint8Array([100, 150, 200, 255]));
});

test('the terminal sends input after open and delivers typed output events', async () => {
  await cryptoReady();
  const send = jest.fn();
  const emit = jest.fn();
  const session = new BrowserTerminal(send, emit, jest.fn());
  session.command('open_terminal', { terminal_id: 7, rows: 24, cols: 80 });
  expect(send).toHaveBeenCalledWith({ $case: 'terminal_action', value: { union: { $case: 'open', value: { terminal_id: 7, rows: 24, cols: 80 } } } });
  session.receive(TerminalResponse.fromPartial({ union: { $case: 'opened', value: { terminal_id: 7, success: true } } }));
  const data = new TextEncoder().encode('你好');
  session.command('send_terminal_input', { terminal_id: 7, data: '你好' });
  expect(send).toHaveBeenCalledWith({ $case: 'terminal_action', value: { union: { $case: 'data', value: { terminal_id: 7, compressed: false, data } } } });
  session.receive(TerminalResponse.fromPartial({ union: { $case: 'data', value: { terminal_id: 7, data } } }));
  expect(emit).toHaveBeenCalledWith('terminal_response', { terminal_id: 7, type: 'data', data: '5L2g5aW9' });
  const oversized = new Uint8Array(4 * 1024 * 1024 + 1);
  session.receive(TerminalResponse.fromPartial({ union: { $case: 'data', value: { terminal_id: 7, data: oversized } } }));
  expect(emit).toHaveBeenLastCalledWith('terminal_response', { terminal_id: 7, type: 'error', message: 'Could not read terminal output' });
});

test('a browser folder download contains the exact file bytes and an empty folder', async () => {
  jest.useFakeTimers();
  const create = jest.spyOn(URL, 'createObjectURL').mockReturnValue('blob:test-download');
  const revoke = jest.spyOn(URL, 'revokeObjectURL').mockImplementation(() => {});
  const link = { click: jest.fn(), remove: jest.fn(), download: '' };
  const browser = { document: { createElement: () => link, body: { append: jest.fn() } } } as unknown as Window;
  const emit = jest.fn();
  const send = jest.fn();
  try {
    const files = new BrowserFiles(browser, send, () => 0, emit);
    files.action('send_files', { id: 7, path: '/tmp/sample', is_remote: true, is_dir: true });
    expect(send).toHaveBeenNthCalledWith(1, {
      $case: 'file_action', value: { union: { $case: 'read_empty_dirs', value: { path: '/tmp/sample', include_hidden: false } } },
    });
    const reply = (response: NonNullable<FileResponse['union']>) => files.receive(Message.fromPartial({ union: {
      $case: 'file_response', value: { union: response },
    } }));
    expect(send).toHaveBeenCalledTimes(1);
    reply({ $case: 'done', value: { id: 7, file_num: 0 } });
    expect(link.click).not.toHaveBeenCalled();
    reply({ $case: 'empty_dirs', value: { path: '/tmp/sample', empty_dirs: [{ id: 0, path: '/tmp/sample/empty', entries: [] }] } });
    expect(send).toHaveBeenNthCalledWith(2, {
      $case: 'file_action', value: { union: { $case: 'send', value: { id: 7, path: '/tmp/sample', include_hidden: false, file_num: 0, file_type: 0 } } },
    });
    reply({ $case: 'dir', value: { id: 7, path: '/tmp/sample', entries: [
      { name: 'folder/note.txt', size: 4n, modified_time: 1n, entry_type: FileType.File, is_hidden: false },
    ] } });
    const data = new TextEncoder().encode('text');
    reply({ $case: 'block', value: { id: 7, file_num: 0, data, compressed: false, blk_id: 0 } });
    reply({ $case: 'done', value: { id: 7, file_num: 1 } });
    expect(link.download).toBe('sample.zip');
    expect(link.click).toHaveBeenCalledTimes(1);
    expect(emit).toHaveBeenCalledWith('job_done', { id: 7, file_num: 1 });
    const file = create.mock.calls[0][0] as Blob;
    const entries = unzipSync(new Uint8Array(await file.arrayBuffer()));
    expect(entries['folder/note.txt']).toEqual(data);
    expect(entries['empty/']).toHaveLength(0);
  } finally {
    jest.runAllTimers();
    jest.useRealTimers();
    create.mockRestore();
    revoke.mockRestore();
  }
});
