import { av1I444KeyFrame, probeHeight, probeWidth, vp9I444KeyFrame } from '../codecs/vectors/probes';
import { Chroma, type DisplayInfo, type EncodedVideoFrame, SupportedDecoding, SupportedDecoding_PreferCodec, type VideoFrame as WireVideoFrame } from './generated/message';
import { compressedVideoLimit, ExtraVideoWorker, ownAccessUnit, SoftwareVideo } from './software_decode';
import {
  type DecoderCapabilities, type VideoCapabilities, type VideoChroma, type WireCodec, codecLabel, codecProfiles,
  emptyDecoders, fromBase64, nativeChroma, streamProfile, supportsCodec, supportsTrueColor, wireCodecs,
} from './video_formats';

const nativeProbeTimeout = 2000;

function probeNative(config: VideoDecoderConfig, sample?: Uint8Array<ArrayBuffer>): Promise<boolean> {
  return new Promise((resolve) => {
    let decoder: VideoDecoder | undefined;
    let finished = false;
    let decoded444 = false;
    const timer = setTimeout(() => finish(false), nativeProbeTimeout);
    function finish(supported: boolean) {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      if (decoder && decoder.state !== 'closed') decoder.close();
      resolve(supported);
    }

    void Promise.resolve().then(() => VideoDecoder.isConfigSupported(config)).then(async ({ supported }) => {
      if (finished || !supported || !sample) {
        finish(Boolean(supported));
        return;
      }
      decoder = new VideoDecoder({
        output: (frame) => {
          if (!finished && frame.format === 'I444' && frame.codedWidth === probeWidth && frame.codedHeight === probeHeight) {
            decoded444 = true;
          }
          frame.close();
        },
        error: () => finish(false),
      });
      decoder.configure(config);
      decoder.decode(new EncodedVideoChunk({ type: 'key', timestamp: 0, data: sample }));
      await decoder.flush();
      finish(decoded444);
    }).catch(() => finish(false));
  });
}

export async function probeDecoders(): Promise<DecoderCapabilities> {
  const decoders = emptyDecoders();
  if (typeof VideoDecoder === 'undefined') return decoders;
  const ordinary = wireCodecs.map(async (codec) => {
    if (await probeNative({ codec: codecProfiles[codec], optimizeForLatency: true })) decoders.ordinary.add(codec);
  });
  const i444 = typeof EncodedVideoChunk === 'undefined' ? [] : [
    ['vp9s', vp9I444KeyFrame],
    ['av1s', av1I444KeyFrame],
  ] as const;
  await Promise.all([...ordinary, ...i444.map(async ([codec, fixture]) => {
    const sample = fromBase64(fixture);
    const profile = streamProfile(codec, sample);
    if (profile && await probeNative({
      codec: profile.config, codedWidth: probeWidth, codedHeight: probeHeight, optimizeForLatency: true,
    }, sample)) decoders.i444.add(codec);
  })]);
  return decoders;
}

const preferences: Record<WireCodec, SupportedDecoding_PreferCodec> = {
  vp8s: SupportedDecoding_PreferCodec.VP8, vp9s: SupportedDecoding_PreferCodec.VP9, av1s: SupportedDecoding_PreferCodec.AV1,
  h264s: SupportedDecoding_PreferCodec.H264, h265s: SupportedDecoding_PreferCodec.H265,
};

export function sessionDecoding(capabilities: VideoCapabilities, preference = '', preferI444 = false): SupportedDecoding {
  const codec = `${preference.toLowerCase()}s` as WireCodec;
  return SupportedDecoding.fromPartial({
    ability_vp8: Number(supportsCodec(capabilities, 'vp8s')), ability_vp9: Number(supportsCodec(capabilities, 'vp9s')),
    ability_av1: Number(supportsCodec(capabilities, 'av1s')), ability_h264: Number(supportsCodec(capabilities, 'h264s')),
    ability_h265: Number(supportsCodec(capabilities, 'h265s')),
    prefer: supportsCodec(capabilities, codec) ? preferences[codec] : SupportedDecoding_PreferCodec.Auto,
    i444: {
      vp9: supportsTrueColor(capabilities, 'vp9s'), av1: supportsTrueColor(capabilities, 'av1s'),
    },
    prefer_chroma: preferI444 ? Chroma.I444 : Chroma.I420,
  });
}

interface VideoBridge {
  onVideoFrame?: ((display: number, frame: VideoFrame) => void) | null;
  onRgba?: (display: number, pixels: Uint8Array) => void;
}

export const maxDisplayDecoders = 8;

type StreamProfile = NonNullable<ReturnType<typeof streamProfile>>;
type SoftwareDecoder = Pick<SoftwareVideo, 'close' | 'push'>;

interface DisplayDecoder {
  codec: WireCodec;
  profile: StreamProfile;
  native?: VideoDecoder;
  software?: SoftwareDecoder;
  key?: EncodedVideoFrame;
  sequence: number;
  refreshRequested?: boolean;
}

export interface VideoQualitySample {
  fps: string;
  codec_format: string;
  chroma: VideoChroma;
}

function copyDecoders({ ordinary, i444 }: DecoderCapabilities): DecoderCapabilities {
  return { ordinary: new Set(ordinary), i444: new Set(i444) };
}

function nativeFailureKey(codec: WireCodec, { config }: StreamProfile): string {
  if (codec === 'h264s') return config.slice(0, 7);
  if (codec === 'vp8s') return config;
  return config.split('.', 2).join('.');
}

export class BrowserVideo {
  private readonly displays = new Map<number, DisplayDecoder>();
  private readonly nativeFailures = new Map<number, Set<string>>();
  private readonly failures = new Map<string, { error: string; reported: boolean }>();
  private readonly delivered = new Map<number, number>();
  private latest?: { state: DisplayDecoder; codec: string; chroma: VideoChroma };
  private activeCapabilities: VideoCapabilities;
  private extraWorker = new ExtraVideoWorker();
  private scratch?: HTMLCanvasElement;
  private layout: readonly DisplayInfo[] = [];
  private selected = new Set<number>();

  constructor(
    private bridge: Window & VideoBridge,
    private probed: VideoCapabilities,
    private refresh: (display: number) => void,
    private reportError: (error: string) => void,
    private capabilitiesChanged: () => void,
    private kvm?: { frameDecoded: () => void; geometryMismatch: () => void },
  ) {
    this.activeCapabilities = this.copyCapabilities();
  }

  get capabilities(): VideoCapabilities { return this.activeCapabilities; }

  setCapabilities(probed: VideoCapabilities): void {
    this.probed = probed;
    this.activeCapabilities = this.copyCapabilities();
  }

  private copyCapabilities(): VideoCapabilities {
    return { native: copyDecoders(this.probed.native), software: copyDecoders(this.probed.software) };
  }

  setDisplayLayout(layout: readonly DisplayInfo[], initial?: number): void {
    const changed: number[] = [];
    for (const display of this.displays.keys()) {
      const previous = this.layout[display];
      const next = layout[display];
      if (!next || previous.name !== next.name || previous.width !== next.width || previous.height !== next.height) {
        this.stopDisplay(display);
        this.nativeFailures.delete(display);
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
    const selected = new Set(valid);
    for (const display of this.selected) {
      if (selected.has(display)) continue;
      this.stopDisplay(display);
      this.delivered.delete(display);
    }
    this.selected = selected;
    return valid;
  }

  push(message: WireVideoFrame): void {
    const display = message.display;
    if (!this.selected.has(display)) return;
    const video = message.union;
    if (!video || video.$case === 'rgb' || video.$case === 'yuv') return;
    const codec = video.$case;

    const { frames } = video.value;
    for (let index = 0; index < frames.length; ++index) {
      if (!this.selected.has(display)) return;
      const frame = frames[index];
      let state = this.displays.get(display);
      const previous = state?.codec === codec ? state : undefined;
      const profile = (frame.key ? streamProfile(codec, frame.data) : undefined) ?? previous?.profile ?? { config: codecProfiles[codec] };
      if (!this.isAvailable(codec, profile)) {
        if (frame.key || previous) this.stopDisplay(display);
        this.reportUnavailable(codec, profile);
        continue;
      }
      if (frame.key && (!previous || previous.profile.config !== profile.config)) {
        this.stopDisplay(display);
        state = { codec, profile, sequence: 0 };
        this.displays.set(display, state);
      }
      if (!state || state.codec !== codec) continue;
      if (state.native && state.native.decodeQueueSize > 12) {
        this.stopBackend(state);
        if (!frame.key) this.requestRefresh(display, state);
      }
      if (!state.native && !state.software && frame.key) this.open(display, state);
      if (state.native && this.decodeNative(display, state, state.native, frame)) continue;
      if (!state.software) continue;
      if (codec === 'vp8s' || codec === 'vp9s') {
        const end = this.vpxBatchEnd(codec, frames, index + 1, profile);
        state.software.push(frames.slice(index, end));
        index = end - 1;
      } else {
        state.software.push([frame]);
      }
    }
  }

  private vpxBatchEnd(codec: 'vp8s' | 'vp9s', frames: EncodedVideoFrame[], start: number, profile: StreamProfile): number {
    if (codec === 'vp8s') return frames.length;
    for (let index = start; index < frames.length; ++index) {
      if (!frames[index].key) continue;
      const next = streamProfile(codec, frames[index].data);
      if (next && next.config !== profile.config) return index;
    }
    return frames.length;
  }

  sample(elapsedSeconds: number): VideoQualitySample {
    const rates = Object.fromEntries([...this.selected].map((display) => [display, Math.floor((this.delivered.get(display) ?? 0) / elapsedSeconds)]));
    this.delivered.clear();
    return { fps: JSON.stringify(rates), codec_format: this.latest?.codec ?? '-', chroma: this.latest?.chroma ?? '-' };
  }

  close(): void {
    for (const display of this.displays.keys()) this.stopDisplay(display);
    this.extraWorker = new ExtraVideoWorker();
    this.activeCapabilities = this.copyCapabilities();
    this.nativeFailures.clear();
    this.failures.clear();
    this.delivered.clear();
    this.layout = [];
    this.selected.clear();
    this.scratch = undefined;
  }

  private isAvailable(codec: WireCodec, profile: StreamProfile): boolean {
    return profile.i444 ? supportsTrueColor(this.activeCapabilities, profile.i444) : supportsCodec(this.activeCapabilities, codec);
  }

  private supports(backend: DecoderCapabilities, { codec, profile }: DisplayDecoder): boolean {
    return profile.i444 ? backend.i444.has(profile.i444) : backend.ordinary.has(codec);
  }

  private open(display: number, state: DisplayDecoder): void {
    state.refreshRequested = false;
    state.sequence = 0;
    const { codec, profile } = state;
    if (!this.supports(this.activeCapabilities.native, state) ||
        this.nativeFailures.get(display)?.has(nativeFailureKey(codec, profile))) {
      if (this.supports(this.activeCapabilities.software, state)) this.openSoftware(display, state);
      else this.exhausted(display, state, `This browser cannot decode ${codecLabel(codec)}`);
      return;
    }

    try {
      const decoder = new VideoDecoder({
        output: (output) => {
          if (this.displays.get(display) !== state || state.native !== decoder) {
            output.close();
            return;
          }
          this.render(display, state, decoder, output);
        },
        error: (error) => {
          if (this.displays.get(display) === state && state.native === decoder) this.nativeFailure(display, state, error.message);
        },
      });
      state.native = decoder;
      decoder.configure({ codec: profile.config, optimizeForLatency: true });
    } catch (error) {
      if (this.retireNative(display, state, error instanceof Error ? error.message : 'Could not open video decoder')) {
        this.openSoftware(display, state);
      }
    }
  }

  private decodeNative(display: number, state: DisplayDecoder, decoder: VideoDecoder, frame: EncodedVideoFrame): boolean {
    state.key = frame.key && frame.data.byteLength <= compressedVideoLimit ? ownAccessUnit(frame) : undefined;
    try {
      decoder.decode(new EncodedVideoChunk({
        type: frame.key ? 'key' : 'delta',
        timestamp: state.sequence++,
        data: frame.data.buffer instanceof ArrayBuffer
          ? frame.data as Uint8Array<ArrayBuffer> : new Uint8Array(frame.data),
      }));
      return true;
    } catch (error) {
      if (state.native !== decoder) return true;
      if (this.retireNative(display, state, error instanceof Error ? error.message : 'Video decode failed')) {
        if (frame.key) this.openSoftware(display, state);
        else this.requestRefresh(display, state);
      }
      return false;
    }
  }

  private stopDisplay(display: number): void {
    const state = this.displays.get(display);
    this.displays.delete(display);
    if (state) this.stopBackend(state);
  }

  private stopBackend(state: DisplayDecoder): void {
    const { native, software } = state;
    state.native = undefined;
    state.software = undefined;
    state.key = undefined;
    if (this.latest?.state === state) this.latest = undefined;
    if (native && native.state !== 'closed') native.close();
    software?.close();
  }

  private retireNative(display: number, state: DisplayDecoder, error: string): boolean {
    if (this.displays.get(display) !== state) return false;
    let failed = this.nativeFailures.get(display);
    if (!failed) this.nativeFailures.set(display, failed = new Set());
    failed.add(nativeFailureKey(state.codec, state.profile));
    this.stopBackend(state);
    if (this.supports(this.activeCapabilities.software, state)) return true;
    this.exhausted(display, state, error);
    return false;
  }

  private nativeFailure(display: number, state: DisplayDecoder, error: string): void {
    const key = state.key;
    if (!this.retireNative(display, state, error)) return;
    if (key) this.openSoftware(display, state).push([key]);
    else this.requestRefresh(display, state);
  }

  private requestRefresh(display: number, state: DisplayDecoder): void {
    if (state.refreshRequested) return;
    state.refreshRequested = true;
    this.refresh(display);
  }

  private openSoftware(display: number, state: DisplayDecoder): SoftwareDecoder {
    const { codec } = state;
    const current = () => this.displays.get(display) === state && state.software === decoder;
    const output = (pixels: Uint8Array, chroma: VideoChroma) => {
      if (!current() || !this.bridge.onRgba) return;
      this.bridge.onRgba(display, pixels);
      if (current()) this.frameDelivered(display, state, chroma);
    };
    const refresh = () => { if (current()) this.refresh(display); };
    const failure = (error: string) => { if (current()) this.exhausted(display, state, error); };
    const geometry = this.kvm ? (width: number, height: number) => current() && this.acceptsFrameSize(display, width, height) : undefined;
    const decoder: SoftwareDecoder = codec === 'vp8s' || codec === 'vp9s'
      ? new SoftwareVideo(codec, output, refresh, failure, geometry)
      : this.extraWorker.create(display, codec, output, refresh, failure, geometry);
    state.software = decoder;
    return decoder;
  }

  private exhausted(display: number, state: DisplayDecoder, error: string): void {
    if (this.displays.get(display) !== state) return;
    this.stopBackend(state);
    const { codec, profile } = state;
    if (this.isAvailable(codec, profile)) {
      for (const backend of Object.values(this.activeCapabilities)) {
        if (profile.i444) backend.i444.delete(profile.i444);
        else backend.ordinary.delete(codec);
      }
      if (wireCodecs.some((remaining) => supportsCodec(this.activeCapabilities, remaining))) {
        this.failures.set(this.failureKey(codec, profile), { error, reported: false });
        this.capabilitiesChanged();
        return;
      }
    }
    this.reportUnavailable(codec, profile, error);
  }

  private reportUnavailable(codec: WireCodec, profile: StreamProfile, error?: string): void {
    const key = this.failureKey(codec, profile);
    const failure = this.failures.get(key);
    if (failure?.reported) return;
    const message = failure?.error ?? error ?? `This browser cannot decode ${codecLabel(codec)}${profile.i444 ? ' in 4:4:4' : ''}`;
    this.failures.set(key, { error: message, reported: true });
    this.reportError(message);
  }

  private failureKey(codec: WireCodec, profile: StreamProfile): string { return profile.i444 ? `${codec}/444` : codec; }

  private frameDelivered(display: number, state: DisplayDecoder, chroma: VideoChroma): void {
    this.delivered.set(display, (this.delivered.get(display) ?? 0) + 1);
    this.latest = { state, codec: codecLabel(state.codec), chroma };
    this.kvm?.frameDecoded();
  }

  private acceptsFrameSize(display: number, width: number, height: number): boolean {
    if (!this.kvm) return true;
    const expected = this.layout[display];
    if (expected?.width === width && expected.height === height) return true;
    this.kvm.geometryMismatch();
    return false;
  }

  private render(display: number, state: DisplayDecoder, decoder: VideoDecoder, frame: VideoFrame): void {
    const width = frame.displayWidth;
    const height = frame.displayHeight;
    const chroma = nativeChroma(frame.format);
    if (!this.acceptsFrameSize(display, width, height)) {
      frame.close();
      return;
    }
    const delivered = () => {
      if (this.displays.get(display) === state && state.native === decoder) this.frameDelivered(display, state, chroma);
    };
    const transfer = this.bridge.onVideoFrame;
    if (typeof transfer === 'function') {
      try {
        transfer(display, frame);
        delivered();
        return;
      } catch (error) {
        console.debug('Could not render the video frame using the GPU callback', error);
      }
    }
    try {
      if (!this.bridge.onRgba || this.displays.get(display) !== state || state.native !== decoder) return;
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
      delivered();
    } catch (error) {
      this.reportError(error instanceof Error ? error.message : 'Could not draw the remote screen');
    } finally {
      frame.close();
    }
  }
}
