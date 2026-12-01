import { zipSync, type Zippable } from 'fflate';
import { decompress } from './compression';
import {
  FileEntry, FileType, type FileAction, type FileDirectory, type FileResponse, type FileTransferBlock,
  type FileTransferDigest, type FileTransferSendConfirmRequest, type Message,
} from './generated/message';
import { text } from './settings';
import { StreamingDownload, downloadCancelled, oneWayTransferError, savePicker } from './streaming_download';

type WireAction = NonNullable<FileAction['union']>;
type WireResponse = NonNullable<FileResponse['union']>;
type SendPacket = (message: NonNullable<Message['union']>) => void;
type Emit = (name: string, payload: Record<string, unknown>) => void;
type DirectoryPicker = Window & { showDirectoryPicker?: () => Promise<FileSystemDirectoryHandle> };
type DirectoryEntries = FileSystemDirectoryHandle & { values(): AsyncIterable<FileSystemHandle> };

export interface StreamingDownloadSlot {
  job?: StreamingDownload;
}

interface DownloadOwner {
  current(): boolean;
  canCancel(): boolean;
  uiCurrent(): boolean;
  canStream(): boolean;
}

const blockSize = 128 * 1024;
const maxDownloadBytes = 128 * 1024 * 1024;
const maxTreeEntries = 10_000;
const directoryMetadataTimeout = 15_000;

interface SelectedFile {
  path: string;
  file: File;
}

interface SelectedTree {
  name: string;
  directory: boolean;
  files: SelectedFile[];
  empty: string[];
}

interface TransferJob {
  id: number;
  started: number;
  transferred: number;
}

interface UploadJob extends TransferJob {
  tree: SelectedTree;
  destination: string;
  file: number;
  waiting: boolean;
  writing: boolean;
}

interface DownloadFile {
  name: string;
  size: bigint;
  parts: Uint8Array[];
  bytes: number;
}

interface DownloadJob extends TransferJob {
  path: string;
  name: string;
  directory: boolean;
  includeHidden: boolean;
  metadataTimer?: ReturnType<typeof setTimeout>;
  files: DownloadFile[];
  empty: string[];
}

const basename = (path: string) => path.replaceAll('\\', '/').replace(/\/+$/, '').split('/').at(-1) ?? '';

function safePart(name: string): boolean {
  return name.length > 0 && name !== '.' && name !== '..' && !/[<>:"/\\|?*\u0000-\u001f]/.test(name) &&
    !/[. ]$/.test(name) && !/^(?:CON|AUX|NUL|PRN|COM[1-9]|LPT[1-9])(?:\.|$)/i.test(name);
}

function safeRelative(path: string): string {
  const parts = path.replaceAll('\\', '/').split('/');
  if (parts.length > 64 || !parts.every(safePart)) throw new Error('Invalid transfer file path');
  return parts.join('/');
}

function idFrom(value: unknown): number {
  if (typeof value !== 'number' || !Number.isInteger(value) || value <= 0 || value > 0x7fffffff) throw new Error('Invalid transfer ID');
  return value;
}

function displayEntry(entry: FileEntry) {
  return { ...entry, size: Number(entry.size), modified_time: Number(entry.modified_time) };
}

function offsetConfirm(id: number, file_num: number, offset = 0): FileTransferSendConfirmRequest {
  return { id, file_num, union: { $case: 'offset_blk', value: offset } };
}

export class BrowserFiles {
  private selected = new Map<number, SelectedTree>();
  private uploads = new Map<number, UploadJob>();
  private downloads = new Map<number, DownloadJob>();
  private streaming?: StreamingDownload;
  private readonly streamedIds = new Set<number>();
  private windowedReadSupported = false;
  private lastWindowedReadId = 0;
  private serial = 0;
  private internalId = -1;
  private generation = 0;

  constructor(private browser: DirectoryPicker, private send: SendPacket, private buffered: () => number, private emit: Emit) {}

  clear(): void {
    this.revokeFilePermission();
    this.lastWindowedReadId = 0;
    ++this.generation;
    this.streamedIds.clear();
    this.selected.clear();
    this.uploads.clear();
    for (const job of this.downloads.values()) clearTimeout(job.metadataTimer);
    this.downloads.clear();
  }

  startSingleDownload(payload: Record<string, unknown>, slot: StreamingDownloadSlot, owner: DownloadOwner): boolean {
    const id = idFrom(payload.id);
    if (this.streamedIds.has(id) || this.downloads.has(id) || this.uploads.has(id)) return true;
    const path = text(payload.path);
    const includeHidden = payload.include_hidden === true;
    const listed = text(payload.listed_size);
    const expected = Number(listed);
    const windowed = this.windowedReadSupported;
    const picker = windowed || owner.canStream() ? savePicker(this.browser) : undefined;
    if (!picker) {
      if (expected > maxDownloadBytes) {
        this.streamingError(id, 'Browser downloads are limited to 128 MiB for this connection');
        return true;
      }
      this.download(id, { path, include_hidden: includeHidden, is_remote: true, is_dir: false });
      return true;
    }
    if (!owner.current()) return false;
    if (windowed && id <= this.lastWindowedReadId) return false;
    const name = text(payload.name);
    if (!path || !safePart(name) || /[\u007f-\u009f\u202a-\u202e\u2066-\u2069]/.test(name)) {
      this.streamingError(id, 'The selected file name is invalid');
      return true;
    }
    if (!/^(0|[1-9]\d{0,15})$/.test(listed) || !Number.isSafeInteger(expected)) {
      this.streamingError(id, 'The listed file size is invalid. Refresh the file list and try again.');
      return true;
    }
    if (slot.job) {
      this.streamingError(id, 'Finish or cancel the current download first');
      return true;
    }
    if (this.browser.navigator.userActivation?.isActive === false) {
      this.streamingError(id, 'Click Download to choose where to save the file');
      return true;
    }
    const generation = this.generation;
    const job: StreamingDownload = new StreamingDownload({ id, path, name, expected, includeHidden }, picker, {
      current: () => this.streaming === job && this.generation === generation && owner.current() &&
        (windowed ? this.windowedReadSupported : owner.canStream()),
      canCancel: () => this.generation === generation && owner.canCancel(),
      request: (action) => this.request(action),
      directory: (directory) => this.emit('file_dir', {
        is_local: false, value: { ...directory, entries: directory.entries.map(displayEntry) },
      }),
      progress: (written, started) => this.progress({ id, transferred: written, started }, 0),
      terminal: (result) => {
        if (this.streaming !== job) return;
        this.streaming = undefined;
        if (!owner.uiCurrent()) return;
        if ('done' in result) this.emit('job_done', { id, file_num: result.done });
        else if (result.error) this.streamingError(id, result.error);
      },
      release: () => { if (slot.job === job) slot.job = undefined; },
    }, windowed);
    if (windowed) this.lastWindowedReadId = id;
    this.streamedIds.add(id);
    this.streaming = job;
    slot.job = job;
    job.start();
    return true;
  }

  retireStream(notify = true): void {
    this.streaming?.retire(notify ? downloadCancelled : undefined);
  }

  revokeFilePermission(): void {
    this.windowedReadSupported = false;
    this.retireStream();
  }

  waitForDownloadCapacity(): Promise<void> | undefined {
    return this.streaming?.waitForCapacity();
  }

  cancelStream(id: number): boolean {
    if (!this.streamedIds.has(id)) return false;
    if (this.streaming?.id === id) this.streaming.retire();
    return true;
  }

  private streamingError(id: number, message: string): void {
    // The job row shows the status label, and the toast gives the reason.
    if (message !== oneWayTransferError) this.emit('toast', { type: 'error', text: message });
    this.error(id, message);
  }

  async selectDirectories(directory: boolean): Promise<void> {
    const generation = this.generation;
    try {
      const selected = directory && this.browser.showDirectoryPicker
        ? [await this.directoryTree(await this.browser.showDirectoryPicker())]
        : await this.chooseFiles(directory);
      if (generation !== this.generation) return;
      const batchId = ++this.serial;
      for (const tree of selected) {
        const id = ++this.serial;
        this.selected.set(id, tree);
        const size = tree.files.reduce((total, item) => total + item.file.size, 0);
        this.emit('selected_files', {
          handleIndex: id, batchId,
          file: { name: tree.name, entry_type: tree.directory ? FileType.Dir : FileType.File,
            modified_time: Math.floor((tree.files[0]?.file.lastModified ?? 0) / 1000), size },
        });
      }
    } catch (error) {
      if (generation !== this.generation || error instanceof DOMException && error.name === 'AbortError') return;
      this.emit('msgbox', { type: 'error', title: 'File transfer', text: error instanceof Error ? error.message : String(error), link: '' });
    }
  }

  private async directoryTree(handle: FileSystemDirectoryHandle): Promise<SelectedTree> {
    const tree: SelectedTree = { name: safeRelative(handle.name), directory: true, files: [], empty: [] };
    let entries = 0;
    const walk = async (directory: DirectoryEntries, prefix: string): Promise<void> => {
      let hasChildren = false;
      for await (const entry of directory.values()) {
        if (++entries > maxTreeEntries) throw new Error('Selected folder contains too many entries');
        hasChildren = true;
        const path = safeRelative(prefix + entry.name);
        if (entry.kind === 'directory') await walk(entry as DirectoryEntries, `${path}/`);
        else tree.files.push({ path, file: await (entry as FileSystemFileHandle).getFile() });
      }
      if (!hasChildren) tree.empty.push(prefix.replace(/\/$/, ''));
    };
    await walk(handle as DirectoryEntries, '');
    return tree;
  }

  private chooseFiles(directory: boolean): Promise<SelectedTree[]> {
    const input = this.browser.document.createElement('input');
    input.type = 'file';
    input.multiple = true;
    input.hidden = true;
    if (directory) input.setAttribute('webkitdirectory', '');
    this.browser.document.body.append(input);
    return new Promise((resolve, reject) => {
      input.addEventListener('cancel', () => { input.remove(); resolve([]); }, { once: true });
      input.addEventListener('change', () => {
        input.remove();
        try {
          const files = [...(input.files ?? [])];
          if (files.length > maxTreeEntries) throw new Error('Selected folder contains too many files');
          if (!directory) {
            resolve(files.map((file) => ({ name: safeRelative(file.name), directory: false, files: [{ path: '', file }], empty: [] })));
            return;
          }
          if (!files.length) { resolve([]); return; }
          const name = safeRelative(files[0].webkitRelativePath).split('/')[0];
          const items = files.map((file) => ({ path: safeRelative(file.webkitRelativePath).slice(name.length + 1), file }));
          resolve([{ name, directory: true, files: items, empty: [] }]);
        } catch (error) {
          reject(error);
        }
      }, { once: true });
      input.click();
    });
  }

  action(command: string, payload: Record<string, unknown>): void {
    const path = text(payload.path);
    if (command === 'read_remote_dir') {
      this.request({ $case: 'read_dir', value: { path, include_hidden: payload.include_hidden === true } });
      return;
    }
    const id = idFrom(payload.id);
    if (command === 'send_local_files') {
      this.upload(id, payload);
      return;
    }
    if (command === 'send_files') {
      this.download(id, payload);
      return;
    }
    if (command === 'cancel_job') {
      this.cancel(id);
      return;
    }
    if (command === 'confirm_override_file') {
      const job = this.uploads.get(id);
      if (!job || !job.waiting || payload.file_num !== job.file || payload.is_upload !== true) return;
      const confirm = payload.need_override === true
        ? offsetConfirm(id, job.file)
        : { id, file_num: job.file, union: { $case: 'skip', value: true } } as const;
      this.request({ $case: 'send_confirm', value: confirm });
      this.uploadConfirm(confirm);
      return;
    }
    if (payload.is_remote !== true && command !== 'remove_all_empty_dirs') return;
    switch (command) {
      case 'create_dir': this.request({ $case: 'create', value: { id, path } }); break;
      case 'rename_file': this.request({ $case: 'rename', value: { id, path, new_name: text(payload.new_name) } }); break;
      case 'remove_file': this.request({ $case: 'remove_file', value: { id, path, file_num: Number(payload.file_num) } }); break;
      case 'read_dir_to_remove_recursive': this.request({ $case: 'all_files', value: { id, path, include_hidden: payload.show_hidden === true } }); break;
      case 'remove_all_empty_dirs': this.request({ $case: 'remove_dir', value: { id, path, recursive: false } }); break;
    }
  }

  receive(message: Message): void {
    const packet = message.union;
    if (packet?.$case === 'file_action' && packet.value.union?.$case === 'send_confirm') {
      this.uploadConfirm(packet.value.union.value);
    }
    if (packet?.$case !== 'file_response') return;
    const response = packet.value.union;
    if (!response) return;
    if (response.$case === 'windowed_read_supported') {
      this.windowedReadSupported = response.value;
      if (!response.value && this.streaming?.windowed) this.retireStream();
      return;
    }
    if ('id' in response.value && this.streamedIds.has(response.value.id)) {
      if (this.streaming?.id === response.value.id) this.streaming.receive(response);
      return;
    }
    try {
      switch (response.$case) {
        case 'dir': this.directory(response.value); break;
        case 'digest': this.digest(response.value); break;
        case 'block': this.block(response.value); break;
        case 'done': this.done(response.value.id, response.value.file_num); break;
        case 'error': this.error(response.value.id, response.value.error, response.value.file_num); break;
        case 'empty_dirs':
          for (const job of this.downloads.values()) {
            if (job.path !== response.value.path || job.metadataTimer === undefined) continue;
            clearTimeout(job.metadataTimer);
            job.metadataTimer = undefined;
            try {
              if (response.value.empty_dirs.length > maxTreeEntries) throw new Error('Remote folder has too many empty directories');
              const normalized = job.path.replaceAll('\\', '/').replace(/\/+$/, '');
              job.empty = response.value.empty_dirs.flatMap((folder) => {
                const path = folder.path.replaceAll('\\', '/');
                if (!path.startsWith(`${normalized}/`)) return [];
                return [safeRelative(path.slice(normalized.length + 1))];
              });
              this.requestDownload(job);
            } catch (error) {
              this.error(job.id, error instanceof Error ? error.message : String(error));
            }
          }
          break;
      }
    } catch (error) {
      if ('id' in response.value) this.error(response.value.id, error instanceof Error ? error.message : String(error));
    }
  }

  private upload(id: number, payload: Record<string, unknown>): void {
    const handle = Number(payload.handle_index);
    const tree = this.selected.get(handle);
    this.selected.delete(handle);
    if (!tree) { this.error(id, 'Select the local files again'); return; }
    const destination = text(payload.to);
    const separator = destination.includes('\\') ? '\\' : '/';
    for (const empty of tree.empty) {
      const path = empty ? destination + separator + empty.replaceAll('/', separator) : destination;
      this.request({ $case: 'create', value: { id: tree.files.length ? this.internalId-- : id, path } });
    }
    if (!tree.files.length) return;
    const job: UploadJob = { id, tree, destination, file: 0, started: performance.now(), transferred: 0, waiting: false, writing: false };
    this.uploads.set(id, job);
    const files = tree.files.map(({ path, file }) => FileEntry.fromPartial({
      name: path.replaceAll('/', separator), entry_type: FileType.File,
      size: BigInt(file.size), modified_time: BigInt(Math.floor(file.lastModified / 1000)),
    }));
    const total_size = files.reduce((size, entry) => size + entry.size, 0n);
    this.request({ $case: 'receive', value: { id, path: destination, files, file_num: 0, total_size } });
    this.probeUpload(job);
  }

  private probeUpload(job: UploadJob): void {
    const item = job.tree.files[job.file];
    if (!item) {
      this.respond({ $case: 'done', value: { id: job.id, file_num: job.file } });
      return;
    }
    job.waiting = true;
    this.respond({ $case: 'digest', value: {
      id: job.id, file_num: job.file, last_modified: BigInt(Math.floor(item.file.lastModified / 1000)),
      file_size: BigInt(item.file.size), is_upload: false, is_identical: false, transferred_size: 0n, is_resume: false,
    } });
  }

  private uploadConfirm(confirm: FileTransferSendConfirmRequest): void {
    const job = this.uploads.get(confirm.id);
    if (!job || !job.waiting || job.writing || confirm.file_num !== job.file) return;
    const action = confirm.union;
    if (!action) return;
    job.waiting = false;
    if (action.$case === 'skip' && action.value) {
      ++job.file;
      this.probeUpload(job);
      return;
    }
    if (action.$case === 'offset_blk' && action.value !== 0) {
      this.error(job.id, 'The remote computer requested an unsupported upload offset', job.file);
      return;
    }
    job.writing = true;
    void this.writeUpload(job).catch((error) => {
      if (this.uploads.get(job.id) === job) this.error(job.id, error instanceof Error ? error.message : String(error), job.file);
    });
  }

  private async writeUpload(job: UploadJob): Promise<void> {
    const item = job.tree.files[job.file];
    if (!item) throw new Error('The upload file is unavailable');
    for (let offset = 0; offset < item.file.size; offset += blockSize) {
      while (this.buffered() > 512 * 1024 && this.uploads.get(job.id) === job) {
        await new Promise((resolve) => setTimeout(resolve, 12));
      }
      if (this.uploads.get(job.id) !== job) return;
      const data = new Uint8Array(await item.file.slice(offset, offset + blockSize).arrayBuffer());
      if (this.uploads.get(job.id) !== job) return;
      this.respond({ $case: 'block', value: { id: job.id, file_num: job.file, data, compressed: false, blk_id: 0 } });
      job.transferred += data.length;
      this.progress(job, job.file);
    }
    this.respond({ $case: 'block', value: { id: job.id, file_num: job.file, data: new Uint8Array(), compressed: false, blk_id: 0 } });
    job.writing = false;
    ++job.file;
    this.probeUpload(job);
  }

  private download(id: number, payload: Record<string, unknown>): void {
    if (payload.is_remote !== true) return;
    const path = text(payload.path);
    const name = safeRelative(basename(path));
    const directory = payload.is_dir === true;
    const includeHidden = payload.include_hidden === true;
    const job: DownloadJob = { id, path, name, directory, includeHidden, files: [], empty: [], started: performance.now(), transferred: 0 };
    this.downloads.set(id, job);
    if (directory) {
      job.metadataTimer = setTimeout(() => this.error(id, 'The remote computer did not send the folder metadata'), directoryMetadataTimeout);
      this.request({ $case: 'read_empty_dirs', value: { path, include_hidden: includeHidden } });
    } else {
      this.requestDownload(job);
    }
  }

  private requestDownload(job: DownloadJob): void {
    this.request({ $case: 'send', value: { id: job.id, path: job.path, include_hidden: job.includeHidden, file_num: 0, file_type: 0 } });
  }

  private directory(directory: FileDirectory): void {
    const job = this.downloads.get(directory.id);
    if (job) {
      if (directory.entries.length > maxTreeEntries) throw new Error('Remote folder has too many files to download');
      const seen = new Set<string>();
      job.files = directory.entries.map((entry) => {
        const name = safeRelative(entry.name || (!job.directory && directory.entries.length === 1 ? job.name : ''));
        if (seen.has(name)) throw new Error('Remote folder contains duplicate file paths');
        seen.add(name);
        return { name, size: entry.size, parts: [], bytes: 0 };
      });
      const expected = [...this.downloads.values()].flatMap((download) => download.files).reduce((total, item) => total + item.size, 0n);
      if (expected > BigInt(maxDownloadBytes)) {
        throw new Error('Browser downloads are limited to 128 MiB');
      }
    }
    this.emit('file_dir', { is_local: false, value: { ...directory, entries: directory.entries.map(displayEntry) } });
  }

  private digest(digest: FileTransferDigest): void {
    const upload = this.uploads.get(digest.id);
    if (digest.is_upload && upload?.waiting && upload.file === digest.file_num) {
      const file = upload.tree.files[upload.file];
      this.emit('override_file_confirm', {
        id: digest.id, file_num: digest.file_num, is_upload: true, is_identical: digest.is_identical,
        read_path: file ? `${upload.tree.name}/${file.path || file.file.name}` : upload.destination,
      });
    } else if (!digest.is_upload && this.downloads.get(digest.id)?.files[digest.file_num]) {
      this.request({ $case: 'send_confirm', value: offsetConfirm(digest.id, digest.file_num) });
    }
  }

  private block(block: FileTransferBlock): void {
    const job = this.downloads.get(block.id);
    if (!job) return;
    const file = job.files[block.file_num];
    if (!file) throw new Error('Received an invalid download file index');
    const data = block.compressed ? decompress(block.data, blockSize) : block.data;
    if (data.length > blockSize || BigInt(file.bytes + data.length) > file.size || job.transferred + data.length > maxDownloadBytes) {
      throw new Error('Received more file data than promised');
    }
    if (data.length) {
      file.parts.push(block.compressed ? data : new Uint8Array(data));
      file.bytes += data.length;
      job.transferred += data.length;
      this.progress(job, block.file_num);
    }
  }

  private done(id: number, file_num: number): void {
    const job = this.downloads.get(id);
    if (job) {
      if (job.metadataTimer !== undefined) return;
      if (job.files.some((file) => BigInt(file.bytes) !== file.size)) throw new Error('The remote download ended before all data arrived');
      if (job.directory) {
        const entries: Zippable = Object.create(null);
        for (const folder of job.empty) entries[`${folder}/`] = new Uint8Array();
        for (const file of job.files) {
          const data = new Uint8Array(file.bytes);
          let offset = 0;
          for (const part of file.parts) { data.set(part, offset); offset += part.length; }
          entries[file.name] = data;
        }
        this.save(`${job.name}.zip`, new Blob([new Uint8Array(zipSync(entries, { level: 0 }))], { type: 'application/zip' }));
      } else {
        const file = job.files[0];
        if (!file) throw new Error('The remote computer returned no download file');
        this.save(job.name, new Blob(file.parts.map((part) => new Uint8Array(part))));
      }
      this.downloads.delete(id);
    }
    this.uploads.delete(id);
    if (id > 0) this.emit('job_done', { id, file_num });
  }

  private save(name: string, blob: Blob): void {
    const url = URL.createObjectURL(blob);
    const link = this.browser.document.createElement('a');
    link.download = name;
    link.href = url;
    link.hidden = true;
    this.browser.document.body.append(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 10_000);
  }

  private progress(job: TransferJob, file_num: number): void {
    const speed = job.transferred * 1000 / Math.max(1, performance.now() - job.started);
    this.emit('job_progress', { id: job.id, file_num, speed, finished_size: job.transferred });
  }

  private error(id: number, err: string, file_num = -1): void {
    if (this.uploads.has(id) || this.downloads.has(id)) this.cancel(id);
    if (id >= 0) this.emit('job_error', { id, file_num, err });
    else this.emit('msgbox', { type: 'error', title: 'File transfer', text: err, link: '' });
  }

  private cancel(id: number): void {
    if (this.cancelStream(id)) return;
    this.uploads.delete(id);
    clearTimeout(this.downloads.get(id)?.metadataTimer);
    this.downloads.delete(id);
    this.request({ $case: 'cancel', value: { id } });
  }

  private request(command: WireAction): void { this.send({ $case: 'file_action', value: { union: command } }); }
  private respond(response: WireResponse): void { this.send({ $case: 'file_response', value: { union: response } }); }
}
