import type LibAv from '@libav.js/variant-webm-vp9';
import type { AudioFormat, EncodedVideoFrame } from './generated/message';

const assetName = 'libav-6.11.9.0.2-webm-vp9';
const opusCodecId = 0x1503c;
let factory: Promise<typeof LibAv> | undefined;

async function softwareLibrary(): Promise<LibAv.LibAV> {
  const bundleDirectory = new URL('./codecs/', import.meta.url);
  factory ??= import(new URL(`${assetName}.mjs`, bundleDirectory).href).then((module) => module.default);
  const wrapper = await factory;
  return wrapper.LibAV({ base: bundleDirectory.href, nothreads: true });
}

export type SoftwareVideoCodec = 'vp8s' | 'vp9s';

async function decoderName(library: LibAv.LibAV, codec: SoftwareVideoCodec): Promise<string> {
  const names = codec === 'vp8s' ? ['vp8', 'libvpx'] : ['vp9', 'libvpx-vp9'];
  for (const name of names) if (await library.avcodec_find_decoder_by_name(name)) return name;
  return '';
}

export async function probeSoftwareDecoders(): Promise<{ video: Set<SoftwareVideoCodec>; opus: boolean }> {
  const result = { video: new Set<SoftwareVideoCodec>(), opus: false };
  let library: LibAv.LibAV | undefined;
  try {
    library = await softwareLibrary();
    for (const codec of ['vp8s', 'vp9s'] as const) {
      if (await decoderName(library, codec)) result.video.add(codec);
    }
    result.opus = (await library.avcodec_find_decoder_by_name('libopus')) !== 0;
  } catch (error) {
    console.debug('The software decoder could not load', error);
  } finally {
    library?.terminate();
  }
  return result;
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

export class SoftwareVideo {
  private state?: Promise<DecoderState>;
  private queue: EncodedVideoFrame[] = [];
  private working = false;
  private closed = false;
  private waitingForKey = false;
  private sequence = 0;

  constructor(
    private codec: SoftwareVideoCodec,
    private output: (pixels: Uint8Array) => void,
    private refresh: () => void,
    private failure: (text: string) => void,
    private acceptDimensions?: (width: number, height: number) => boolean,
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
        const name = await decoderName(library, this.codec);
        if (!name) throw new Error('The packaged software video decoder is unavailable');
        const [, context, packet, frame] = await library.ff_init_decoder(name, { time_base: [1, 1000] });
        return { library, context, packet, frame };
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
          const pixels = await this.rgba(decoder, item);
          if (!this.closed && pixels) this.output(pixels);
        }
      } finally {
        if (!this.closed) await Promise.all(decoded.map((item) => library.av_frame_free_js(item)));
      }
    }
  }

  private async rgba(decoder: DecoderState, input: number): Promise<Uint8Array | undefined> {
    const { library } = decoder;
    const [width, height, format] = await Promise.all([
      library.AVFrame_width(input), library.AVFrame_height(input), library.AVFrame_format(input),
    ]);
    if (this.acceptDimensions?.(width, height) === false) return;
    if (width <= 0 || height <= 0 || width * height > 8192 * 8192) throw new Error('Invalid software-decoded video frame');
    let scaler = decoder.scaler;
    if (!scaler || scaler.width !== width || scaler.height !== height || scaler.format !== format) {
      if (scaler) {
        await library.sws_freeContext(scaler.context);
        await library.av_frame_free_js(scaler.output);
      }
      const rgbaFormat = library.AV_PIX_FMT_RGBA;
      const context = await library.sws_getContext(width, height, format, width, height, rgbaFormat, 2, 0, 0, 0);
      if (!context) throw new Error('The software decoder cannot convert this video format');
      const output = await library.av_frame_alloc();
      if (!output) throw new Error('The software decoder cannot allocate a display frame');
      await library.AVFrame_width_s(output, width);
      await library.AVFrame_height_s(output, height);
      await library.AVFrame_format_s(output, rgbaFormat);
      scaler = { width, height, format, context, output };
      decoder.scaler = scaler;
    }
    if (await library.sws_scale_frame(scaler.context, scaler.output, input) < 0) throw new Error('The software decoder cannot convert the display frame');
    const frame = await library.ff_copyout_frame_video_packed(scaler.output);
    if (!(frame.data instanceof Uint8Array) || frame.data.length !== 4 * width * height) throw new Error('Invalid software decoder output');
    return frame.data;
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
