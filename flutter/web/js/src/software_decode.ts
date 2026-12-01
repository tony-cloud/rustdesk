import type LibAv from '@libav.js/variant-webm-vp9';
import { av1I444KeyFrame, probeHeight, probeWidth, vp9I444KeyFrame } from '../codecs/vectors/probes';
import type { AudioFormat, EncodedVideoFrame } from './generated/message';
import { type DecoderCapabilities, type VideoChroma, emptyDecoders, fromBase64 } from './video_formats';

const assetName = 'libav-6.11.9.0.2-webm-vp9';
const extraAsset = 'libav-6.11.9.0.2-tcdesk-video';
const opusCodecId = 0x1503c;
const maxExtraPixels = 16_777_216;
const maxExtraDimension = 8192;
const probeTimeout = 5000;
const workerTimeout = 10_000;
const pendingLimit = 8;
export const compressedVideoLimit = 8 * 1024 * 1024;
let factory: Promise<typeof LibAv> | undefined;
let extraFactory: Promise<{
  LibAV(options: LibAv.LibAVOpts & { onWorker: (worker: Worker) => void }): Promise<LibAv.LibAV>;
}> | undefined;

async function softwareLibrary(): Promise<LibAv.LibAV> {
  const bundleDirectory = new URL('./codecs/', import.meta.url);
  factory ??= import(new URL(`${assetName}.mjs`, bundleDirectory).href).then((module) => module.default);
  const wrapper = await factory;
  return wrapper.LibAV({ base: bundleDirectory.href, nothreads: true });
}

export type SoftwareVideoCodec = 'vp8s' | 'vp9s';
export type ExtraVideoCodec = 'av1s' | 'h264s' | 'h265s';
const extraDecoders: Record<ExtraVideoCodec, string> = { av1s: 'libdav1d', h264s: 'h264', h265s: 'hevc' };

async function extraSoftwareLibrary(signal: AbortSignal): Promise<LibAv.LibAV> {
  if (typeof Worker === 'undefined' || typeof WebAssembly === 'undefined') throw new Error('The software video worker is unavailable');
  signal.throwIfAborted();
  const directory = new URL('./codecs/tcdesk-video-r1/', import.meta.url);
  extraFactory ??= import(new URL(`${extraAsset}.mjs`, directory).href).then((module) => module.default);
  let worker: Worker | undefined;
  let cancel: (() => void) | undefined;
  const cancelled = new Promise<never>((_, reject) => {
    cancel = () => reject(signal.reason);
    signal.addEventListener('abort', cancel, { once: true });
  });
  const ready = extraFactory.then(async (wrapper) => {
    signal.throwIfAborted();
    const library = await wrapper.LibAV({
      base: directory.href.slice(0, -1), nothreads: true, noworker: false, nowasm: false,
      onWorker: (spawned) => {
        if (signal.aborted) {
          spawned.terminate();
          signal.throwIfAborted();
        }
        worker = spawned;
      },
    });
    if (!signal.aborted && library.libavjsMode === 'worker' && worker) return library;
    library.terminate();
    worker = undefined;
    signal.throwIfAborted();
    throw new Error('The software video worker is unavailable');
  });
  try {
    return await Promise.race([ready, cancelled]);
  } catch (error) {
    worker?.terminate();
    worker = undefined;
    throw error;
  } finally {
    if (cancel) signal.removeEventListener('abort', cancel);
  }
}

async function decoderName(library: LibAv.LibAV, codec: SoftwareVideoCodec): Promise<string> {
  const names = codec === 'vp8s' ? ['vp8', 'libvpx'] : ['vp9', 'libvpx-vp9'];
  for (const name of names) if (await library.avcodec_find_decoder_by_name(name)) return name;
  return '';
}

function deadline<T>(work: Promise<T>, milliseconds: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  const expired = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new WorkerTimeout('The software video worker did not respond')), milliseconds);
  });
  return Promise.race([work, expired]).finally(() => clearTimeout(timer));
}

class WorkerTimeout extends Error {}

async function withProbeLibrary(load: (signal: AbortSignal) => Promise<LibAv.LibAV>, run: (library: LibAv.LibAV) => Promise<void>): Promise<void> {
  const startup = new AbortController();
  const loading = load(startup.signal);
  let finished = false;
  try {
    await deadline(loading.then(async (library) => { if (!finished) await run(library); }), probeTimeout);
  } catch (error) {
    console.debug('The software decoder could not complete its probe', error);
  } finally {
    finished = true;
    startup.abort();
    void loading.then((library) => library.terminate(), () => undefined);
  }
}

async function probeDecoder(open: () => Promise<DecoderState>, check: (state: DecoderState) => Promise<void>): Promise<void> {
  try {
    const state = await open();
    try {
      await check(state);
    } finally {
      await freeDecoder(state);
    }
  } catch (error) {
    console.debug('A packaged video decoder did not pass its probe', error);
  }
}

async function probeTrueColor(state: DecoderState, sample: string): Promise<boolean> {
  let passed = false;
  await receiveFrames(state, { data: fromBase64(sample), flags: 1 }, async (frame) => {
    const { width, height, format } = await frameFormat(state.library, frame);
    passed ||= width === probeWidth && height === probeHeight && softwareChroma(state.library, format) === '4:4:4';
  });
  return passed;
}

export async function probeSoftwareDecoders(): Promise<{ video: DecoderCapabilities; opus: boolean }> {
  const video = emptyDecoders();
  let opus = false;
  await Promise.all([
    withProbeLibrary(softwareLibrary, async (library) => {
      await Promise.all([
        library.avcodec_find_decoder_by_name('libopus').then((ptr) => { opus = Boolean(ptr); }).catch((error) => {
          console.debug('The packaged Opus decoder is unavailable', error);
        }),
        ...(['vp8s', 'vp9s'] as const).map((codec) => probeDecoder(() => openVpxDecoder(library, codec), async (state) => {
          video.ordinary.add(codec);
          if (codec === 'vp9s' && await probeTrueColor(state, vp9I444KeyFrame)) video.i444.add(codec);
        })),
      ]);
    }),
    withProbeLibrary(extraSoftwareLibrary, async (library) => {
      await Promise.all((['av1s', 'h264s', 'h265s'] as const).map((codec) =>
        probeDecoder(() => openExtraDecoder(library, codec), async (state) => {
          video.ordinary.add(codec);
          if (codec === 'av1s' && await probeTrueColor(state, av1I444KeyFrame)) video.i444.add(codec);
        })));
    }),
  ]);
  return { video: { ordinary: new Set(video.ordinary), i444: new Set(video.i444) }, opus };
}

export function opusHeader({ channels, sample_rate }: AudioFormat): Uint8Array<ArrayBuffer> {
  const description = new Uint8Array(19);
  description.set(new TextEncoder().encode('OpusHead'));
  description[8] = 1;
  description[9] = channels;
  new DataView(description.buffer).setUint32(12, sample_rate, true);
  return description;
}

interface DecoderState {
  library: LibAv.LibAV;
  context: number;
  packet: number;
  frame: number;
  scaler?: { width: number; height: number; format: number; context: number; output: number };
}

async function openVpxDecoder(library: LibAv.LibAV, codec: SoftwareVideoCodec): Promise<DecoderState> {
  const name = await decoderName(library, codec);
  if (!name) throw new Error('The packaged software video decoder is unavailable');
  const [, context, packet, frame] = await library.ff_init_decoder(name, { time_base: [1, 1000] });
  return { library, context, packet, frame };
}

async function openExtraDecoder(library: LibAv.LibAV, codec: ExtraVideoCodec): Promise<DecoderState> {
  const decoder = await library.avcodec_find_decoder_by_name(extraDecoders[codec]);
  if (!decoder) throw new Error('The packaged software video decoder is unavailable');
  const context = await library.avcodec_alloc_context3(decoder);
  if (!context) throw new Error('The software decoder cannot allocate a codec context');
  const state: DecoderState = { library, context, packet: 0, frame: 0 };
  try {
    if (await library.av_opt_set(context, 'max_pixels', String(maxExtraPixels), 0) < 0 ||
        await library.av_opt_set(context, 'threads', '1', 0) < 0 ||
        (codec === 'av1s' && await library.av_opt_set(context, 'flags', '+low_delay', 0) < 0)) {
      throw new Error('The software decoder cannot apply its resource limits');
    }
    await library.AVCodecContext_time_base_s(context, 1, 1000);
    const result = await library.avcodec_open2(context, decoder, 0);
    if (result < 0) throw new Error(`Could not open the software decoder (${await library.ff_error(result)})`);
    state.packet = await library.av_packet_alloc();
    state.frame = await library.av_frame_alloc();
    if (!state.packet || !state.frame) throw new Error('The software decoder cannot allocate a packet or frame');
    return state;
  } catch (error) {
    await freeDecoder(state);
    throw error;
  }
}

async function freeDecoder({ library, context, packet, frame, scaler }: DecoderState): Promise<void> {
  if (scaler) {
    await library.sws_freeContext(scaler.context);
    await library.av_frame_free_js(scaler.output);
  }
  if (frame) await library.av_frame_free_js(frame);
  if (packet) await library.av_packet_free_js(packet);
  await library.avcodec_free_context_js(context);
}

async function receiveFrames({ library, context, packet, frame }: DecoderState, input: LibAv.Packet,
  receive: (frame: number) => Promise<void>): Promise<void> {
  try {
    await library.ff_copyin_packet(packet, input);
    const sent = await library.avcodec_send_packet(context, packet);
    if (sent < 0) throw new Error(`Could not submit the software video packet (${await library.ff_error(sent)})`);
  } finally {
    await library.av_packet_unref(packet);
  }
  for (;;) {
    const result = await library.avcodec_receive_frame(context, frame);
    if (result === -library.EAGAIN || result === library.AVERROR_EOF) return;
    if (result < 0) throw new Error(`Could not decode the software video packet (${await library.ff_error(result)})`);
    try {
      await receive(frame);
    } finally {
      await library.av_frame_unref(frame);
    }
  }
}

async function frameFormat(library: LibAv.LibAV, frame: number): Promise<{ width: number; height: number; format: number }> {
  const [width, height, format] = await Promise.all([
    library.AVFrame_width(frame), library.AVFrame_height(frame), library.AVFrame_format(frame),
  ]);
  return { width, height, format };
}

function softwareChroma(library: LibAv.LibAV, format: number): VideoChroma {
  if (format === library.AV_PIX_FMT_YUV444P || format === library.AV_PIX_FMT_YUVJ444P) return '4:4:4';
  if (format === library.AV_PIX_FMT_YUV420P || format === library.AV_PIX_FMT_YUVJ420P || format === library.AV_PIX_FMT_NV12) return '4:2:0';
  return '-';
}

type SoftwareOutput = (pixels: Uint8Array, chroma: VideoChroma) => void;
type FrameGeometry = (width: number, height: number) => boolean;

export class SoftwareVideo {
  private state?: Promise<DecoderState>;
  private queue: EncodedVideoFrame[] = [];
  private working = false;
  private closed = false;
  private waitingForKey = false;
  private sequence = 0;

  constructor(
    private codec: SoftwareVideoCodec,
    private output: SoftwareOutput,
    private refresh: () => void,
    private failure: (text: string) => void,
    private acceptDimensions?: FrameGeometry,
  ) {}

  push(frames: EncodedVideoFrame[]): void {
    if (this.closed) return;
    if (this.queue.length + frames.length > 8) {
      this.queue.length = 0;
      this.waitingForKey = true;
      this.refresh();
    }
    for (const frame of frames.slice(-8)) {
      if (this.waitingForKey && !frame.key) continue;
      this.waitingForKey = false;
      this.queue.push(frame);
    }
    if (!this.working && this.queue.length) {
      this.working = true;
      void this.decode().catch((error) => {
        if (this.closed) return;
        this.close();
        this.failure(error instanceof Error ? error.message : String(error));
      }).finally(() => { this.working = false; });
    }
  }

  close(): void {
    this.closed = true;
    this.queue.length = 0;
    this.state?.then((decoder) => decoder.library.terminate(), () => undefined);
  }

  private async decode(): Promise<void> {
    this.state ??= softwareLibrary().then(async (library) => {
      try {
        return await openVpxDecoder(library, this.codec);
      } catch (error) {
        library.terminate();
        throw error;
      }
    });
    const decoder = await this.state;
    const { library, context, packet, frame } = decoder;
    while (!this.closed && this.queue.length) {
      const packets = this.queue.splice(0).map((incoming) => ({
        data: incoming.data, flags: Number(incoming.key), pts: this.sequence, dts: this.sequence++,
      }));
      const decoded = await library.ff_decode_multi(context, packet, frame, packets, { copyoutFrame: 'ptr' });
      if (this.closed) return;
      try {
        for (const item of decoded) {
          const { width, height, format } = await frameFormat(library, item);
          if (this.closed) return;
          if (this.acceptDimensions?.(width, height) === false) continue;
          if (width <= 0 || height <= 0 || width * height > 8192 * 8192) throw new Error('Invalid software-decoded video frame');
          const pixels = await rgba(decoder, item, width, height, format);
          if (!this.closed) this.output(pixels, softwareChroma(library, format));
        }
      } finally {
        if (!this.closed) await Promise.all(decoded.map((item) => library.av_frame_free_js(item)));
      }
    }
  }

}

async function rgba(decoder: DecoderState, input: number, width: number, height: number, format: number): Promise<Uint8Array> {
  const { library } = decoder;
  let scaler = decoder.scaler;
  if (!scaler || scaler.width !== width || scaler.height !== height || scaler.format !== format) {
    if (scaler) {
      decoder.scaler = undefined;
      await library.sws_freeContext(scaler.context);
      await library.av_frame_free_js(scaler.output);
    }
    const rgbaFormat = library.AV_PIX_FMT_RGBA;
    const context = await library.sws_getContext(width, height, format, width, height, rgbaFormat, 2, 0, 0, 0);
    if (!context) throw new Error('The software decoder cannot convert this video format');
    const output = await library.av_frame_alloc();
    if (!output) {
      await library.sws_freeContext(context);
      throw new Error('The software decoder cannot allocate a display frame');
    }
    scaler = { width, height, format, context, output };
    decoder.scaler = scaler;
    try {
      await library.AVFrame_width_s(output, width);
      await library.AVFrame_height_s(output, height);
      await library.AVFrame_format_s(output, rgbaFormat);
    } catch (error) {
      decoder.scaler = undefined;
      await library.sws_freeContext(context);
      await library.av_frame_free_js(output);
      throw error;
    }
  }
  if (await library.sws_scale_frame(scaler.context, scaler.output, input) < 0) throw new Error('The software decoder cannot convert the display frame');
  const frame = await library.ff_copyout_frame_video_packed(scaler.output);
  if (!(frame.data instanceof Uint8Array) || frame.data.length !== 4 * width * height) throw new Error('Invalid software decoder output');
  return frame.data;
}

export function ownAccessUnit({ data, key, pts }: EncodedVideoFrame): EncodedVideoFrame {
  if (!(data.buffer instanceof ArrayBuffer) || data.byteOffset !== 0 || data.byteLength !== data.buffer.byteLength) data = new Uint8Array(data);
  return { data, key, pts };
}

export class ExtraVideoWorker {
  private readonly displays = new Set<ExtraSoftwareVideo>();
  private readonly ready = new Set<ExtraSoftwareVideo>();
  private readonly retired = new Set<ExtraSoftwareVideo>();
  private library?: Promise<LibAv.LibAV>;
  private startup?: AbortController;
  private running = false;
  private decoding?: ExtraSoftwareVideo;

  create(displayIndex: number, codec: ExtraVideoCodec, output: SoftwareOutput, refresh: () => void, failure: (error: string) => void,
    acceptDimensions?: FrameGeometry): ExtraSoftwareVideo {
    const display = new ExtraSoftwareVideo(this, displayIndex, codec, output, refresh, failure, acceptDimensions);
    this.displays.add(display);
    return display;
  }

  enqueue(display: ExtraSoftwareVideo): void {
    if (this.decoding === display) return;
    this.ready.add(display);
    this.schedule();
  }

  inFlightBytes(displayIndex: number): number {
    return this.decoding?.displayIndex === displayIndex ? this.decoding.inFlightBytes : 0;
  }

  remove(display: ExtraSoftwareVideo): void {
    this.displays.delete(display);
    this.ready.delete(display);
    if (this.decoding === display || display.hasContext) this.retired.add(display);
    if (!this.displays.size && this.startup) this.terminate();
    this.schedule();
  }

  private load(): Promise<LibAv.LibAV> {
    if (!this.library) {
      const startup = new AbortController();
      this.startup = startup;
      this.library = extraSoftwareLibrary(startup.signal).finally(() => {
        if (this.startup === startup) this.startup = undefined;
      });
    }
    return this.library;
  }

  private schedule(): void {
    if (this.running) return;
    this.running = true;
    queueMicrotask(() => { void this.run(); });
  }

  private async run(): Promise<void> {
    try {
      for (;;) {
        const retired = this.retired.values().next().value;
        if (retired) {
          this.retired.delete(retired);
          try {
            await deadline(retired.release(), workerTimeout);
          } catch (error) {
            this.workerFailed(error);
          }
          continue;
        }
        const display = this.ready.values().next().value;
        if (!display) return;
        this.ready.delete(display);
        this.decoding = display;
        try {
          await deadline(display.decodeOne(() => this.load()), workerTimeout);
        } catch (error) {
          if (error instanceof WorkerTimeout) this.workerFailed(error);
          else display.failed(error);
        } finally {
          this.decoding = undefined;
        }
        if (display.hasPending()) this.ready.add(display);
      }
    } finally {
      this.running = false;
      if (!this.displays.size) this.terminate();
    }
  }

  private workerFailed(error: unknown): void {
    this.terminate();
    for (const display of [...this.displays]) display.failed(error, true);
    this.retired.clear();
  }

  private terminate(): void {
    this.startup?.abort();
    this.startup = undefined;
    void this.library?.then((library) => library.terminate(), () => undefined);
    this.library = undefined;
  }
}

class ExtraSoftwareVideo {
  private state?: DecoderState;
  private readonly queue: EncodedVideoFrame[] = [];
  private queuedBytes = 0;
  private decodingBytes = 0;
  private closed = false;
  private waitingForKey = false;
  private needsRefresh = false;
  private resetDecoder = false;
  private sequence = 0;

  constructor(
    private worker: ExtraVideoWorker,
    readonly displayIndex: number,
    private codec: ExtraVideoCodec,
    private output: SoftwareOutput,
    private refresh: () => void,
    private failure: (error: string) => void,
    private acceptDimensions?: FrameGeometry,
  ) {}

  push(frames: EncodedVideoFrame[]): void {
    if (this.closed) return;
    for (const frame of frames) {
      const bytes = frame.data.byteLength;
      if (bytes > compressedVideoLimit) {
        this.failed(new Error('A software video access unit exceeds the 8 MiB limit'));
        return;
      }
      if (this.waitingForKey && !frame.key) continue;
      const inFlight = this.worker.inFlightBytes(this.displayIndex);
      if (this.queue.length === pendingLimit || this.queuedBytes + inFlight + bytes > compressedVideoLimit) {
        this.queue.length = 0;
        this.queuedBytes = 0;
        this.resetDecoder = true;
        if (!frame.key || inFlight + bytes > compressedVideoLimit) {
          if (!this.waitingForKey) {
            this.waitingForKey = true;
            this.needsRefresh = true;
          }
          continue;
        }
      }
      this.waitingForKey = false;
      this.needsRefresh = false;
      this.queuedBytes += bytes;
      this.queue.push(ownAccessUnit(frame));
    }
    if (this.hasPending()) this.worker.enqueue(this);
  }

  hasPending(): boolean { return this.needsRefresh || this.queue.length > 0; }
  get inFlightBytes(): number { return this.decodingBytes; }
  get hasContext(): boolean { return this.state !== undefined; }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.queue.length = 0;
    this.queuedBytes = 0;
    this.needsRefresh = false;
    this.worker.remove(this);
  }

  failed(error: unknown, workerGone = false): void {
    if (workerGone) this.state = undefined;
    if (this.closed) return;
    this.close();
    const message = error instanceof Error ? error.message : String(error);
    this.failure(message.trim() ? message : 'The software video worker failed');
  }

  async release(): Promise<void> {
    if (this.state) await freeDecoder(this.state);
    this.state = undefined;
  }

  async decodeOne(load: () => Promise<LibAv.LibAV>): Promise<void> {
    if (this.needsRefresh) {
      this.needsRefresh = false;
      this.refresh();
      return;
    }
    const packet = this.queue.shift();
    if (!packet) return;
    this.decodingBytes = packet.data.byteLength;
    this.queuedBytes -= this.decodingBytes;
    const reset = this.resetDecoder;
    this.resetDecoder = false;
    try {
      const library = await load();
      if (this.closed) return;
      this.state ??= await openExtraDecoder(library, this.codec);
      if (this.closed) return;
      const state = this.state;
      if (reset) await library.avcodec_flush_buffers(state.context);
      await receiveFrames(state, { data: packet.data, flags: Number(packet.key), pts: this.sequence, dts: this.sequence++ }, async (frame) => {
        if (this.closed || this.resetDecoder) return;
        const { width, height, format } = await frameFormat(library, frame);
        if (this.closed) return;
        if (width <= 0 || height <= 0 || width > maxExtraDimension || height > maxExtraDimension || width * height > maxExtraPixels) {
          throw new Error('The software-decoded video frame exceeds the display limits');
        }
        if (this.acceptDimensions?.(width, height) === false) return;
        const pixels = await rgba(state, frame, width, height, format);
        if (!this.closed && !this.resetDecoder) this.output(pixels, softwareChroma(library, format));
      });
    } finally {
      this.decodingBytes = 0;
    }
  }
}

export class SoftwareAudio {
  private state?: Promise<DecoderState>;
  private queue: Uint8Array[] = [];
  private working = false;
  private closed = false;
  private sequence = 0;

  constructor(
    private format: AudioFormat,
    private output: (planes: Float32Array[], sampleRate: number) => void,
    private failure: (text: string) => void,
  ) {}

  push(packet: Uint8Array): void {
    if (this.closed || this.queue.length >= 12) return;
    this.queue.push(packet);
    if (this.working) return;
    this.working = true;
    void this.read().catch((error) => {
      if (this.closed) return;
      this.close();
      this.failure(error instanceof Error ? error.message : String(error));
    }).finally(() => { this.working = false; });
  }

  close(): void {
    this.closed = true;
    this.queue.length = 0;
    this.state?.then((state) => state.library.terminate(), () => undefined);
  }

  private async read(): Promise<void> {
    this.state ??= softwareLibrary().then(async (library) => {
      try {
        const codec = await library.avcodec_find_decoder_by_name('libopus');
        if (!codec) throw new Error('The packaged Opus decoder is unavailable');
        const [, context, packet, frame] = await library.ff_init_decoder('libopus', { codecpar: {
          codec_type: library.AVMEDIA_TYPE_AUDIO, codec_id: opusCodecId,
          format: library.AV_SAMPLE_FMT_FLT, sample_rate: this.format.sample_rate, channels: this.format.channels,
          channel_layoutmask: this.format.channels === 1 ? 4 : 3, extradata: opusHeader(this.format),
        } });
        return { library, context, packet, frame };
      } catch (error) {
        library.terminate();
        throw error;
      }
    });
    const { library, context, packet, frame } = await this.state;
    while (!this.closed && this.queue.length) {
      const packets = this.queue.splice(0).map((data) => ({ data, pts: this.sequence++ }));
      const decoded = await library.ff_decode_multi(context, packet, frame, packets);
      if (this.closed) return;
      for (const item of decoded) this.render(library, item);
    }
  }

  private render(library: LibAv.LibAV, frame: LibAv.Frame): void {
    const channels = frame.channels ?? this.format.channels;
    const data = frame.data;
    const rate = frame.sample_rate ?? this.format.sample_rate;
    if (frame.format === library.AV_SAMPLE_FMT_FLTP && Array.isArray(data) && data.every((plane) => plane instanceof Float32Array)) {
      this.output(data, rate);
      return;
    }
    const float = frame.format === library.AV_SAMPLE_FMT_FLT && data instanceof Float32Array;
    const signed = frame.format === library.AV_SAMPLE_FMT_S16 && data instanceof Int16Array;
    if (!float && !signed) throw new Error('Unsupported software audio sample format');
    const count = Math.floor(data.length / channels);
    const planes = Array.from({ length: channels }, () => new Float32Array(count));
    for (let sample = 0; sample < count; ++sample) {
      for (let ch = 0; ch < channels; ++ch) planes[ch][sample] = data[sample * channels + ch] / (signed ? 32768 : 1);
    }
    this.output(planes, rate);
  }
}
