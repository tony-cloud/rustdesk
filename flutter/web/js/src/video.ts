import { type DisplayInfo, type EncodedVideoFrame, SupportedDecoding, SupportedDecoding_PreferCodec, VideoFrame as WireVideoFrame } from './generated/message';
import { type SoftwareVideoCodec, SoftwareVideo } from './software_decode';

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

export function sessionDecoding(decoders: Set<WireCodec>, preference = ''): SupportedDecoding {
  const preferred = new Map<WireCodec, SupportedDecoding_PreferCodec>([
    ['vp8s', SupportedDecoding_PreferCodec.VP8], ['vp9s', SupportedDecoding_PreferCodec.VP9],
    ['av1s', SupportedDecoding_PreferCodec.AV1], ['h264s', SupportedDecoding_PreferCodec.H264], ['h265s', SupportedDecoding_PreferCodec.H265],
  ]);
  const codec = `${preference.toLowerCase()}s` as WireCodec;
  return SupportedDecoding.fromPartial({
    ability_vp8: Number(decoders.has('vp8s')), ability_vp9: Number(decoders.has('vp9s')),
    ability_av1: Number(decoders.has('av1s')), ability_h264: Number(decoders.has('h264s')),
    ability_h265: Number(decoders.has('h265s')),
    prefer: decoders.has(codec) ? preferred.get(codec) : SupportedDecoding_PreferCodec.Auto,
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
  private readonly software = new Map<number, { codec: SoftwareVideoCodec; decoder: SoftwareVideo }>();
  private readonly unavailable = new Set<WireCodec>();
  private scratch?: HTMLCanvasElement;
  private layout: readonly DisplayInfo[] = [];
  private selected = new Set<number>();
  private epoch = 0;

  constructor(
    private bridge: Window & VideoBridge,
    private codecs: Set<WireCodec>,
    private softwareCodecs: Set<SoftwareVideoCodec>,
    private refresh: (display: number) => void,
    private reportError: (error: string) => void,
    private kvm?: { frameDecoded: () => void; geometryMismatch: () => void },
  ) {}

  setDisplayLayout(layout: readonly DisplayInfo[], initial?: number): void {
    const changed: number[] = [];
    for (const display of new Set([...this.displays.keys(), ...this.software.keys()])) {
      const previous = this.layout[display];
      const next = layout[display];
      if (!next || previous.name !== next.name || previous.width !== next.width || previous.height !== next.height) {
        this.stopDisplay(display);
        this.closeSoftware(display);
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
    for (const display of this.software.keys()) if (!this.selected.has(display)) this.closeSoftware(display);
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
      if ((codec === 'vp8s' || codec === 'vp9s') && this.softwareCodecs.has(codec)) {
        this.softwareDecode(display, codec, video.value.frames);
        return;
      }
      this.fail(codec, `This browser cannot decode ${codec.slice(0, -1).toUpperCase()}`);
      return;
    }

    this.closeSoftware(display);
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
        this.nativeFailure(display, codec, error instanceof Error ? error.message : 'Video decode failed');
        return;
      }
    }
  }

  close(): void {
    ++this.epoch;
    for (const display of this.displays.keys()) this.stopDisplay(display);
    for (const display of this.software.keys()) this.closeSoftware(display);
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
        this.nativeFailure(display, format, error.message);
      },
    });
    try {
      decoder.configure({ codec, optimizeForLatency: true });
      const state = { codec: format, pendingKey: true, sequence: 0, decoder };
      this.displays.set(display, state);
      return state;
    } catch (error) {
      decoder.close();
      this.nativeFailure(display, format, error instanceof Error ? error.message : 'Could not open video decoder');
    }
  }

  private stopDisplay(display: number): void {
    const decoder = this.displays.get(display)?.decoder;
    this.displays.delete(display);
    if (decoder && decoder.state !== 'closed') decoder.close();
  }

  private nativeFailure(display: number, format: WireCodec, message: string): void {
    if ((format === 'vp8s' || format === 'vp9s') && this.softwareCodecs.has(format)) {
      this.codecs.delete(format);
      this.refresh(display);
    } else {
      this.fail(format, message);
    }
  }

  private softwareDecode(display: number, codec: SoftwareVideoCodec, packets: EncodedVideoFrame[]): void {
    this.stopDisplay(display);
    let state = this.software.get(display);
    if (!state || state.codec !== codec) {
      const atKeyFrame = packets.findIndex((packet) => packet.key);
      if (atKeyFrame === -1) return;
      packets = packets.slice(atKeyFrame);
      this.closeSoftware(display);
      const decoder = new SoftwareVideo(codec, (pixels) => {
        if (!this.bridge.onRgba) return;
        this.bridge.onRgba(display, pixels);
        this.kvm?.frameDecoded();
      },
        () => this.refresh(display), (message) => this.fail(codec, message),
        this.kvm ? (width, height) => this.acceptsFrameSize(display, width, height) : undefined);
      state = { codec, decoder };
      this.software.set(display, state);
    }
    state.decoder.push(packets);
  }

  private closeSoftware(display: number): void {
    this.software.get(display)?.decoder.close();
    this.software.delete(display);
  }

  private fail(format: WireCodec, message: string): void {
    if (this.unavailable.has(format)) return;
    this.unavailable.add(format);
    this.reportError(message);
  }

  private acceptsFrameSize(display: number, width: number, height: number): boolean {
    if (!this.kvm) return true;
    const expected = this.layout[display];
    if (expected?.width === width && expected.height === height) return true;
    this.kvm.geometryMismatch();
    return false;
  }

  private render(display: number, frame: VideoFrame): void {
    const width = frame.displayWidth;
    const height = frame.displayHeight;
    if (!this.acceptsFrameSize(display, width, height)) {
      frame.close();
      return;
    }
    const transfer = this.bridge.onVideoFrame;
    if (typeof transfer === 'function') {
      try {
        transfer(display, frame);
        this.kvm?.frameDecoded();
        return;
      } catch (error) {
        console.debug('Could not render the video frame using the GPU callback', error);
      }
    }
    try {
      if (!this.bridge.onRgba) return;
      if (!this.scratch) this.scratch = this.bridge.document.createElement('canvas');
      const canvas = this.scratch;
      if (canvas.width !== width || canvas.height !== height) {
        canvas.width = width;
        canvas.height = height;
      }
      const context = canvas.getContext('2d', { willReadFrequently: true });
      if (!context) throw new Error('This browser does not support RGBA video rendering');
      context.drawImage(frame, 0, 0, width, height);
      const { data } = context.getImageData(0, 0, width, height);
      this.bridge.onRgba(display, new Uint8Array(data.buffer, data.byteOffset, data.byteLength));
      this.kvm?.frameDecoded();
    } catch (error) {
      this.reportError(error instanceof Error ? error.message : 'Could not draw the remote screen');
    } finally {
      frame.close();
    }
  }
}
