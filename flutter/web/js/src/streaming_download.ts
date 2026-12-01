import { decompress } from './compression';
import { FileType, type FileAction, type FileDirectory, type FileResponse } from './generated/message';

type WireAction = NonNullable<FileAction['union']>;
type WireResponse = NonNullable<FileResponse['union']>;
type SavePicker = (options: { suggestedName: string }) => Promise<FileSystemFileHandle>;
type SavePickerWindow = Window & {
  showSaveFilePicker?: SavePicker;
  FileSystemFileHandle?: typeof FileSystemFileHandle;
};
type Result = { done: number } | { error?: string };

const blockSize = 128 * 1024;
const maxQueuedBytes = 4 * 1024 * 1024;
const maxQueuedBlocks = 64;
const windowBlocks = 32;
const diskTimeout = 30_000;
const responseTimeout = 30_000;
export const downloadCancelled = 'The download was cancelled';
export const oneWayTransferError = 'one-way-file-transfer-tip';

export function savePicker(browser: SavePickerWindow): SavePicker | undefined {
  if (!browser.isSecureContext || browser.top !== browser ||
    typeof browser.showSaveFilePicker !== 'function' ||
    typeof browser.FileSystemFileHandle?.prototype.createWritable !== 'function') return;
  return browser.showSaveFilePicker.bind(browser);
}

interface SelectedFile {
  id: number;
  path: string;
  name: string;
  expected: number;
  includeHidden: boolean;
}

interface Callbacks {
  current(): boolean;
  canCancel(): boolean;
  request(action: WireAction): void;
  directory(directory: FileDirectory): void;
  progress(written: number, started: number): void;
  terminal(result: Result): void;
  release(): void;
}

export class StreamingDownload {
  private readonly queue: Uint8Array<ArrayBuffer>[] = [];
  private pendingBytes = 0;
  private pendingBlocks = 0;
  private capacity?: Promise<void>;
  private resumeReader?: () => void;
  private accepted = 0;
  private written = 0;
  private writer?: FileSystemWritableFileStream;
  private deadline?: ReturnType<typeof setTimeout>;
  private responseDeadline?: ReturnType<typeof setTimeout>;
  private windowRemaining = 0;
  private writtenBlocks = 0n;
  private opening = false;
  private draining = false;
  private aborting = false;
  private closing = false;
  private retired = false;
  private sent = false;
  private header = false;
  private confirmed = false;
  private eof = false;
  private done?: number;
  private started = 0;

  constructor(private file: SelectedFile, private picker: SavePicker, private callbacks: Callbacks,
    readonly windowed: boolean) {}

  get id(): number { return this.file.id; }

  waitForCapacity(): Promise<void> | undefined {
    if (this.windowed || this.retired || this.closing || this.hasCapacity()) return;
    return this.capacity ??= new Promise<void>((resume) => { this.resumeReader = resume; });
  }

  private hasCapacity(): boolean {
    return this.pendingBlocks < maxQueuedBlocks && this.pendingBytes <= maxQueuedBytes - blockSize;
  }

  private resumeReads(): void {
    this.resumeReader?.();
    this.resumeReader = undefined;
    this.capacity = undefined;
  }

  start(): void {
    this.opening = true;
    void this.open();
  }

  private async open(): Promise<void> {
    try {
      let handle: FileSystemFileHandle;
      try {
        handle = await this.picker({ suggestedName: this.file.name });
      } catch (error) {
        if (!this.ownsJob()) return;
        this.retire(error instanceof DOMException && error.name === 'AbortError'
          ? 'Save dialog cancelled'
          : 'Could not open the save dialog. Click Download again to choose a destination.');
        return;
      }
      if (!this.ownsJob()) return;
      try {
        const options = { keepExistingData: false, mode: 'exclusive' } as const;
        this.writer = await handle.createWritable(options);
      } catch (error) {
        if (!this.ownsJob()) return;
        this.retire(error instanceof DOMException && error.name === 'NoModificationAllowedError'
          ? 'The selected file is already in use. Choose a different destination.'
          : 'Could not open the selected file for writing');
        return;
      }
      if (!this.ownsJob()) {
        this.abortWriter();
        return;
      }
      const { id, path, includeHidden } = this.file;
      this.started = performance.now();
      this.sent = true;
      if (this.windowed) this.armResponseDeadline();
      this.callbacks.request({
        $case: this.windowed ? 'open_windowed_read' : 'send',
        value: { id, path, include_hidden: includeHidden, file_num: 0, file_type: 0 },
      });
    } catch {
      if (!this.retired) this.retire('Could not start the download');
    } finally {
      this.opening = false;
      this.releaseWhenIdle();
    }
  }

  receive(response: WireResponse): void {
    if (!this.ownsJob()) return;
    if (!this.sent) return;
    try {
      switch (response.$case) {
        case 'dir': {
          const directory = response.value;
          const [entry] = directory.entries;
          if (this.header || directory.path !== this.file.path || directory.entries.length !== 1 ||
            entry.entry_type !== FileType.File || (entry.name && entry.name !== this.file.name)) {
            throw new Error('The remote computer returned an invalid download header');
          }
          if (entry.size !== BigInt(this.file.expected)) {
            throw new Error('The file size changed. Refresh the file list and try again.');
          }
          this.header = true;
          this.callbacks.directory(directory);
          if (this.windowed) this.grantWindow();
          break;
        }
        case 'digest': {
          const { file_num, is_upload, file_size } = response.value;
          if (this.windowed || !this.header || this.confirmed || this.accepted || this.eof || this.done !== undefined ||
            file_num !== 0 || is_upload || file_size !== BigInt(this.file.expected)) {
            throw new Error('The remote computer returned invalid download confirmation data');
          }
          this.confirmed = true;
          this.callbacks.request({ $case: 'send_confirm', value: {
            id: this.id, file_num: 0, union: { $case: 'offset_blk', value: 0 },
          } });
          break;
        }
        case 'block': {
          const { file_num, data, compressed } = response.value;
          if (!this.header || file_num !== 0 || data.length > blockSize) {
            throw new Error('The remote computer sent an invalid download block');
          }
          if (this.windowed) {
            if (!this.windowRemaining) throw new Error('The remote computer sent a block outside its download window');
            if (this.eof || this.done !== undefined || (!data.length &&
              (compressed || this.accepted !== this.file.expected))) {
              throw new Error('The remote computer sent an invalid download block');
            }
          }
          if (!data.length && !compressed) {
            this.eof = true;
            if (this.windowed) this.armResponseDeadline();
            break;
          }
          if (this.eof || this.done !== undefined) throw new Error('The remote computer sent data after the end of the file');
          this.admit(data, compressed);
          break;
        }
        case 'done': {
          const { file_num } = response.value;
          if (!this.header || (this.windowed && !this.eof) || (file_num !== 0 && file_num !== 1) || this.done !== undefined ||
            this.accepted !== this.file.expected) {
            throw new Error('The remote download ended before all data arrived');
          }
          this.done = file_num;
          clearTimeout(this.responseDeadline);
          this.startDrain();
          break;
        }
        case 'error':
          this.retire(response.value.error === oneWayTransferError
            ? oneWayTransferError : 'The remote computer could not send the selected file');
          break;
      }
    } catch (error) {
      this.retire(error instanceof Error ? error.message : 'Could not receive the selected file');
    }
  }

  private admit(data: Uint8Array, compressed: boolean): void {
    const decoded = compressed ? decompress(data, blockSize) : data;
    const size = decoded.byteLength;
    if (!size || size > this.file.expected - this.accepted) {
      throw new Error('The remote computer sent an unexpected amount of file data');
    }
    if (this.pendingBlocks >= maxQueuedBlocks || size > maxQueuedBytes - this.pendingBytes) {
      throw new Error('The destination could not keep up with the download');
    }
    this.queue.push(new Uint8Array(decoded));
    this.accepted += size;
    this.pendingBlocks++;
    this.pendingBytes += size;
    if (this.windowed) {
      if (--this.windowRemaining === 0) clearTimeout(this.responseDeadline);
      else this.armResponseDeadline();
    }
    this.startDrain();
  }

  private startDrain(): void {
    if (this.draining) return;
    this.draining = true;
    void this.drain();
  }

  private async drain(): Promise<void> {
    try {
      const writer = this.writer;
      if (!writer) return;
      while (this.ownsJob()) {
        const chunk = this.queue.shift();
        if (!chunk) break;
        this.armDeadline();
        await writer.write(chunk);
        clearTimeout(this.deadline);
        if (!this.ownsJob()) return;
        this.pendingBlocks--;
        this.pendingBytes -= chunk.byteLength;
        if (this.hasCapacity()) this.resumeReads();
        this.written += chunk.byteLength;
        this.callbacks.progress(this.written, this.started);
        if (this.windowed) {
          this.writtenBlocks++;
          if (this.windowRemaining === 0 && this.pendingBlocks === 0) this.grantWindow();
        }
      }
      if (this.done === undefined || !this.ownsJob()) return;
      if (this.written !== this.file.expected) {
        this.retire('The download ended before the selected file was written');
        return;
      }
      this.closing = true;
      this.armDeadline();
      await writer.close();
      if (!this.ownsJob()) return;
      this.retired = true;
      this.callbacks.terminal({ done: this.done });
    } catch {
      if (this.ownsJob()) this.retire(this.closing
        ? 'Could not finish saving the selected file'
        : 'Could not write to the selected file');
    } finally {
      clearTimeout(this.deadline);
      this.draining = false;
      this.releaseWhenIdle();
    }
  }

  private ownsJob(): boolean {
    if (this.retired) return false;
    if (this.callbacks.current()) return !this.retired;
    this.retire(downloadCancelled);
    return false;
  }

  retire(reason?: string): void {
    if (this.retired) return;
    this.retired = true;
    this.resumeReads();
    clearTimeout(this.deadline);
    clearTimeout(this.responseDeadline);
    this.queue.length = 0;
    this.abortWriter();
    this.callbacks.terminal({ error: reason });
    if (this.sent && this.callbacks.canCancel()) this.callbacks.request({ $case: 'cancel', value: { id: this.id } });
    this.releaseWhenIdle();
  }

  private abortWriter(): void {
    if (!this.writer || this.closing) return;
    this.aborting = true;
    const writer = this.writer;
    this.writer = undefined;
    void this.abort(writer);
  }

  private async abort(writer: FileSystemWritableFileStream): Promise<void> {
    try {
      await writer.abort();
    } catch {
      // A rejected write may already have errored the writable stream.
    } finally {
      this.aborting = false;
      this.releaseWhenIdle();
    }
  }

  private armDeadline(): void {
    this.deadline = setTimeout(() => this.retire('The destination stopped responding. Try saving to another location.'), diskTimeout);
  }

  private armResponseDeadline(): void {
    clearTimeout(this.responseDeadline);
    this.responseDeadline = setTimeout(() => this.retire('The remote computer stopped sending the download'), responseTimeout);
  }

  private grantWindow(): void {
    if (!this.ownsJob()) return;
    this.windowRemaining = windowBlocks;
    this.armResponseDeadline();
    this.callbacks.request({ $case: 'next_read_window', value: { id: this.id, written_blocks: this.writtenBlocks } });
  }

  private releaseWhenIdle(): void {
    if (this.retired && !this.opening && !this.draining && !this.aborting) {
      this.writer = undefined;
      this.callbacks.release();
    }
  }
}
