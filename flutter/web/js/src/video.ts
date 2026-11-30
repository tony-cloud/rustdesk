import { type DisplayInfo, type EncodedVideoFrame, SupportedDecoding, SupportedDecoding_PreferCodec, VideoFrame as WireVideoFrame } from './generated/message';

type WireCodec = 'vp8s' | 'vp9s' | 'av1s' | 'h264s' | 'h265s';

const codecProfiles: Record<WireCodec, string> = {
  vp8s: 'vp8',
  vp9s: 'vp09.00.41.08',
  av1s: 'av01.0.08M.08',
  h264s: 'avc1.42E01F',
  h265s: 'hev1.1.6.L93.B0',
};

export async function probeDecoders(): Promise<Set<WireCodec>> {
  const decoders = new Set<WireCodec>();
  if (typeof VideoDecoder === 'undefined') return decoders;
  for (const [format, codec] of Object.entries(codecProfiles)) {
    try {
      if ((await VideoDecoder.isConfigSupported({ codec, optimizeForLatency: true })).supported) {
        decoders.add(format as WireCodec);
      }
    } catch (error) {
      console.debug(`Decoder ${codec} is unavailable`, error);
    }
  }
  return decoders;
}

export function sessionDecoding(decoders: Set<WireCodec>): SupportedDecoding {
  return SupportedDecoding.fromPartial({
    ability_vp8: Number(decoders.has('vp8s')), ability_vp9: Number(decoders.has('vp9s')),
    ability_av1: Number(decoders.has('av1s')), ability_h264: Number(decoders.has('h264s')),
    ability_h265: Number(decoders.has('h265s')),
    prefer: decoders.has('vp9s') ? SupportedDecoding_PreferCodec.VP9 : SupportedDecoding_PreferCodec.Auto,
  });
}

interface VideoBridge {
  onVideoFrame?: ((display: number, frame: VideoFrame) => void) | null;
  onRgba?: (display: number, pixels: Uint8Array) => void;
}

export const maxDisplayDecoders = 8;

interface DisplayDecoder {
  codec: WireCodec;
  pendingKey: boolean;
  sequence: number;
  decoder: VideoDecoder;
}

function annexBProfile(data: Uint8Array, codec: 'h264s' | 'h265s'): string | undefined {
  for (let i = 0; i + 6 < data.length; i++) {
    if (data[i] !== 0 || data[i + 1] !== 0) continue;
    const start = data[i + 2] === 1 ? i + 3 : data[i + 2] === 0 && data[i + 3] === 1 ? i + 4 : 0;
    if (!start) continue;
    if (codec === 'h264s' && (data[start] & 31) === 7) {
      return 'avc1.' + [...data.subarray(start + 1, start + 4)].map((byte) => byte.toString(16).padStart(2, '0')).join('');
    }
    // HEVC's profile-tier-level begins after the two-byte SPS NAL header.
    if (codec === 'h265s' && ((data[start] >> 1) & 63) === 33 && start + 14 < data.length) {
      const profileByte = data[start + 3];
      const tier = (profileByte & 32) !== 0 ? 'H' : 'L';
      const profileSpace = ['', 'A', 'B', 'C'][profileByte >> 6];
      const profile = profileByte & 31;
      const fields: number[] = [];
      // Annex B emulation-prevention bytes are not part of the parameter set.
      for (let p = start + 4; p < data.length && fields.length < 11; ++p) {
        if (p >= start + 6 && data[p - 2] === 0 && data[p - 1] === 0 && data[p] === 3) continue;
        fields.push(data[p]);
      }
      if (fields.length < 11) return undefined;
      let flags = 0;
      for (let n = 0; n < 32; ++n) {
        if ((fields[n >> 3] & (0x80 >> (n & 7))) !== 0) flags += 2 ** n;
      }
      const constraints = fields.slice(4, 10);
      while (constraints[constraints.length - 1] === 0) constraints.pop();
      const bytes = constraints.map((byte) => byte.toString(16).padStart(2, '0').toUpperCase());
      return [`hev1`, `${profileSpace}${profile}`, flags.toString(16).toUpperCase(), `${tier}${fields[10]}`, ...bytes].join('.');
    }
  }
  return undefined;
}

export class BrowserVideo {
  private readonly displays = new Map<number, DisplayDecoder>();
  private readonly unavailable = new Set<WireCodec>();
  private scratch?: HTMLCanvasElement;
  private layout: readonly DisplayInfo[] = [];
  private selected = new Set<number>();
  private epoch = 0;

  constructor(
    private bridge: Window & VideoBridge,
    private codecs: Set<WireCodec>,
    private refresh: (display: number) => void,
    private reportError: (error: string) => void,
  ) {}

  setDisplayLayout(layout: readonly DisplayInfo[], initial?: number): void {
    const changed: number[] = [];
    for (const display of this.displays.keys()) {
      const previous = this.layout[display];
      const next = layout[display];
      if (!next || previous.name !== next.name || previous.width !== next.width || previous.height !== next.height) {
        this.stopDisplay(display);
        changed.push(display);
      }
    }
    this.layout = layout;
    if (initial !== undefined) this.selectDisplays([initial]);
    else this.selectDisplays([...this.selected]);
    for (const display of changed) if (this.selected.has(display)) this.refresh(display);
  }

  selectDisplays(displays: number[]): number[] {
    const valid = [...new Set(displays)].filter((display) =>
      Number.isInteger(display) && display >= 0 && display < this.layout.length);
    if (valid.length > maxDisplayDecoders) return [];
    this.selected = new Set(valid);
    for (const display of this.displays.keys()) if (!this.selected.has(display)) this.stopDisplay(display);
    return valid;
  }

  push(message: WireVideoFrame): void {
    const display = message.display;
    if (!this.selected.has(display)) return;
    const video = message.union;
    if (!video || video.$case === 'rgb' || video.$case === 'yuv') return;
    if (video.value.frames.length === 0) return;
    const codec = video.$case;
    if (this.unavailable.has(codec)) return;
    if (!this.codecs.has(codec)) {
      this.fail(codec, `This browser cannot decode ${codec.slice(0, -1).toUpperCase()}`);
      return;
    }

    let state = this.displays.get(display);
    for (const frame of video.value.frames) {
      if (!state || state.codec !== codec || state.decoder.state === 'closed') {
        if (!frame.key) continue;
        this.stopDisplay(display);
        state = this.open(display, codec, frame);
        if (!state) return;
      }
      if (state.decoder.decodeQueueSize > 12) {
        if (!state.pendingKey) {
          state.decoder.reset();
          state = undefined;
          this.stopDisplay(display);
          this.refresh(display);
        }
        continue;
      }
      if (state.pendingKey && !frame.key) continue;
      try {
        state.decoder.decode(new EncodedVideoChunk({
          type: frame.key ? 'key' : 'delta',
          timestamp: state.sequence++,
          data: new Uint8Array(frame.data),
        }));
        state.pendingKey = false;
      } catch (error) {
        this.stopDisplay(display);
        this.fail(codec, error instanceof Error ? error.message : 'Video decode failed');
        return;
      }
    }
  }

  close(): void {
    ++this.epoch;
    for (const display of this.displays.keys()) this.stopDisplay(display);
    this.unavailable.clear();
    this.layout = [];
    this.selected.clear();
    this.scratch = undefined;
  }

  private open(display: number, format: WireCodec, first: EncodedVideoFrame): DisplayDecoder | undefined {
    const epoch = this.epoch;
    const codec = (format === 'h264s' || format === 'h265s' ? annexBProfile(first.data, format) : undefined) ?? codecProfiles[format];
    const decoder = new VideoDecoder({
      output: (frame) => {
        if (epoch !== this.epoch || this.displays.get(display)?.decoder !== decoder) {
          frame.close();
          return;
        }
        this.render(display, frame);
      },
      error: (error) => {
        if (epoch !== this.epoch || this.displays.get(display)?.decoder !== decoder) return;
        this.stopDisplay(display);
        this.fail(format, error.message);
      },
    });
    try {
      decoder.configure({ codec, optimizeForLatency: true });
      const state = { codec: format, pendingKey: true, sequence: 0, decoder };
      this.displays.set(display, state);
      return state;
    } catch (error) {
      decoder.close();
      this.fail(format, error instanceof Error ? error.message : 'Could not open video decoder');
    }
  }

  private stopDisplay(display: number): void {
    const decoder = this.displays.get(display)?.decoder;
    this.displays.delete(display);
    if (decoder && decoder.state !== 'closed') decoder.close();
  }

  private fail(format: WireCodec, message: string): void {
    if (this.unavailable.has(format)) return;
    this.unavailable.add(format);
    this.reportError(message);
  }

  private render(display: number, frame: VideoFrame): void {
    const transfer = this.bridge.onVideoFrame;
    if (typeof transfer === 'function') {
      try {
        transfer(display, frame);
        return;
      } catch (error) {
        console.debug('Could not render the video frame using the GPU callback', error);
      }
    }
    try {
      if (!this.bridge.onRgba) return;
      if (!this.scratch) this.scratch = this.bridge.document.createElement('canvas');
      const canvas = this.scratch;
      const width = frame.displayWidth;
      const height = frame.displayHeight;
      if (canvas.width !== width || canvas.height !== height) {
        canvas.width = width;
        canvas.height = height;
      }
      const context = canvas.getContext('2d', { willReadFrequently: true });
      if (!context) throw new Error('This browser does not support RGBA video rendering');
      context.drawImage(frame, 0, 0, width, height);
      const { data } = context.getImageData(0, 0, width, height);
      this.bridge.onRgba(display, new Uint8Array(data.buffer, data.byteOffset, data.byteLength));
    } catch (error) {
      this.reportError(error instanceof Error ? error.message : 'Could not draw the remote screen');
    } finally {
      frame.close();
    }
  }
}
