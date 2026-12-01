import { av1I444KeyFrame, vp9I444KeyFrame } from '../codecs/vectors/probes';
import { DisplayInfo, type EncodedVideoFrame, VideoFrame as WireVideoFrame } from './generated/message';
import { type VideoChroma, type WireCodec, emptyDecoders, fromBase64 } from './video_formats';

const nativeInstances: NativeDecoder[] = [];
const softwareInstances: SoftwareDecoder[] = [];
let configureFailure = '';

class NativeDecoder {
  static async isConfigSupported() { return { supported: true }; }
  state: CodecState = 'unconfigured';
  codec = '';
  decodeQueueSize = 0;
  decode = jest.fn();
  close = jest.fn(() => { this.state = 'closed'; });

  constructor(private callbacks: VideoDecoderInit) { nativeInstances.push(this); }
  configure({ codec }: VideoDecoderConfig) {
    this.codec = codec;
    if (configureFailure && codec.startsWith(configureFailure)) throw new DOMException('Profile unavailable');
    this.state = 'configured';
  }

  async flush() { this.output(this.codec.startsWith('vp09.01') ? 'I444' : null); }
  fail() { this.callbacks.error(new DOMException('Asynchronous decoder failure')); }
  output(format: string | null, displayWidth = 64): VideoFrame {
    const frame = { format, codedWidth: 64, codedHeight: 48, displayWidth, displayHeight: 48, close: jest.fn() } as unknown as VideoFrame;
    this.callbacks.output(frame);
    return frame;
  }
}

class SoftwareDecoder {
  push = jest.fn<void, [EncodedVideoFrame[]]>();
  close = jest.fn();

  constructor(readonly codec: WireCodec, readonly output: (pixels: Uint8Array, chroma: VideoChroma) => void,
    _refresh: () => void, readonly fail: (message: string) => void) { softwareInstances.push(this); }
}

jest.doMock('./software_decode', () => ({
  ...jest.requireActual('./software_decode'),
  SoftwareVideo: SoftwareDecoder,
  ExtraVideoWorker: class { create(_display: number, ...args: ConstructorParameters<typeof SoftwareDecoder>) { return new SoftwareDecoder(...args); } },
}));
const { BrowserVideo, probeDecoders, sessionDecoding } = jest.requireActual<typeof import('./video')>('./video');

const originalDecoder = globalThis.VideoDecoder;
const originalChunk = globalThis.EncodedVideoChunk;
beforeEach(() => {
  nativeInstances.length = softwareInstances.length = 0;
  configureFailure = '';
  globalThis.VideoDecoder = NativeDecoder as unknown as typeof VideoDecoder;
  globalThis.EncodedVideoChunk = class {} as unknown as typeof EncodedVideoChunk;
});
afterEach(() => {
  globalThis.VideoDecoder = originalDecoder;
  globalThis.EncodedVideoChunk = originalChunk;
});

function packet(display: number, codec: 'vp9s' | 'av1s' | 'h264s', data: Uint8Array, key = true): WireVideoFrame {
  return WireVideoFrame.fromPartial({ display, union: { $case: codec, value: { frames: [{ data, key }] } } });
}

const vp9Main = Uint8Array.of(0x82);
const vp9High = fromBase64(vp9I444KeyFrame);
const av1High = fromBase64(av1I444KeyFrame);
const layout = [DisplayInfo.fromPartial({ width: 64, height: 48 }), DisplayInfo.fromPartial({ width: 64, height: 48 })];

test('true-color probe requires a matching decoded format and releases every probe decoder', async () => {
  const native = await probeDecoders();
  expect(native.ordinary).toEqual(new Set(['vp8s', 'vp9s', 'av1s', 'h264s', 'h265s']));
  expect(native.i444).toEqual(new Set(['vp9s']));
  expect(nativeInstances.map((decoder) => decoder.codec)).toEqual([
    'vp09.01.41.08.03.01.01.01.00', 'av01.1.00M.08.0.000.01.01.01.0',
  ]);
  for (const decoder of nativeInstances) {
    expect(decoder.close).toHaveBeenCalledTimes(1);
    expect(decoder.output('I444').close).toHaveBeenCalledTimes(1);
  }
});

test('switching profiles retires callbacks, falls back with the current key, and withdraws exhausted true color', () => {
  const native = emptyDecoders();
  const software = emptyDecoders();
  native.ordinary.add('vp9s').add('av1s');
  native.i444.add('vp9s').add('av1s');
  software.ordinary.add('av1s');
  software.i444.add('vp9s').add('av1s');
  const gpu = jest.fn();
  const rgba = jest.fn();
  const refresh = jest.fn();
  const report = jest.fn();
  const offer = jest.fn();
  const frameDecoded = jest.fn();
  const geometryMismatch = jest.fn();
  const video = new BrowserVideo({ onRgba: rgba, onVideoFrame: gpu } as unknown as Window,
    { native, software }, refresh, report, offer, { frameDecoded, geometryMismatch });
  video.setDisplayLayout(layout, 0);
  video.selectDisplays([0, 1]);

  video.push(packet(0, 'vp9s', vp9Main));
  const first = nativeInstances.at(-1)!;
  first.output('NV12');
  expect(video.sample(1)).toEqual({ fps: '{"0":1,"1":0}', codec_format: 'VP9', chroma: '4:2:0' });
  video.push(packet(0, 'vp9s', vp9High));
  const high = nativeInstances.at(-1)!;
  expect(high.codec).toMatch(/^vp09\.01\./);
  expect(high.decode).toHaveBeenCalledTimes(1);
  expect(first.output('I420').close).toHaveBeenCalledTimes(1);
  expect(video.sample(1)).toEqual({ fps: '{"0":0,"1":0}', codec_format: '-', chroma: '-' });
  high.fail();
  const fallback = softwareInstances.at(-1)!;
  expect(fallback.push).toHaveBeenCalledWith([expect.objectContaining({ key: true, data: vp9High })]);
  expect(refresh).not.toHaveBeenCalled();
  expect(high.output('I444').close).toHaveBeenCalledTimes(1);
  fallback.output(new Uint8Array(4), '4:4:4');
  expect(video.sample(1)).toEqual({ fps: '{"0":1,"1":0}', codec_format: 'VP9', chroma: '4:4:4' });

  video.push(packet(0, 'vp9s', vp9Main));
  const restored = nativeInstances.at(-1)!;
  expect(restored.codec).toMatch(/^vp09\.00\./);
  fallback.output(new Uint8Array(4), '4:4:4');
  restored.output('I420', 32);
  expect(geometryMismatch).toHaveBeenCalledTimes(1);
  restored.output('I420');
  configureFailure = 'av01.1.';
  video.push(packet(1, 'av1s', av1High));
  const av1 = softwareInstances.at(-1)!;
  expect(av1.codec).toBe('av1s');
  av1.output(new Uint8Array(4), '4:4:4');
  expect(video.sample(1)).toEqual({ fps: '{"0":1,"1":1}', codec_format: 'AV1', chroma: '4:4:4' });
  av1.fail('Software decoder failed');
  expect(offer).toHaveBeenCalledTimes(1);
  expect(sessionDecoding(video.capabilities).ability_av1).toBe(1);
  expect(sessionDecoding(video.capabilities).i444).toEqual({ vp8: false, vp9: true, av1: false, h264: false, h265: false });
  video.push(packet(1, 'av1s', av1High));
  video.push(packet(1, 'av1s', av1High));
  expect(report.mock.calls).toEqual([['Software decoder failed']]);
  video.close();
  av1.output(new Uint8Array(4), '4:4:4');
  restored.output('I420');
  expect(gpu).toHaveBeenCalledTimes(2);
  expect(rgba).toHaveBeenCalledTimes(2);
  expect(frameDecoded).toHaveBeenCalledTimes(4);
  expect(sessionDecoding(video.capabilities).i444?.av1).toBe(true);
});

test('a late native failure after a delta requests one refresh and waits for a replacement key', () => {
  const native = emptyDecoders();
  const software = emptyDecoders();
  native.ordinary.add('h264s');
  software.ordinary.add('h264s');
  const refresh = jest.fn();
  const video = new BrowserVideo({} as Window, { native, software }, refresh, jest.fn(), jest.fn());
  const first = Uint8Array.of(0, 0, 0, 1, 0x67, 100, 0, 40, 0, 0);
  video.setDisplayLayout(layout, 0);
  video.push(packet(0, 'h264s', first));
  const decoder = nativeInstances[0];
  expect(decoder.codec).toBe('avc1.640028');
  video.push(packet(0, 'h264s', Uint8Array.of(1), false));
  decoder.fail();
  decoder.fail();
  video.push(packet(0, 'h264s', Uint8Array.of(2), false));
  expect(refresh.mock.calls).toEqual([[0]]);
  expect(softwareInstances).toHaveLength(0);
  video.push(packet(0, 'h264s', first));
  expect(softwareInstances[0].push).toHaveBeenCalledWith([expect.objectContaining({ key: true, data: first })]);
  video.close();
});

test('VP9 software keeps each legacy protobuf batch together until a profile changes', () => {
  const software = emptyDecoders();
  software.ordinary.add('vp9s');
  software.i444.add('vp9s');
  const video = new BrowserVideo({} as Window, { native: emptyDecoders(), software }, jest.fn(), jest.fn(), jest.fn());
  video.setDisplayLayout(layout, 0);
  video.push(packet(0, 'vp9s', vp9Main));
  const delta = { data: Uint8Array.of(1), key: false, pts: 0n };
  const ordinary = [delta, { ...delta, data: vp9Main, key: true }, ...Array(7).fill(delta)];
  const high = { ...delta, data: vp9High, key: true };
  video.push({ display: 0, union: { $case: 'vp9s', value: { frames: [...ordinary, high, delta] } } });
  expect(softwareInstances[0].push.mock.calls[1]).toEqual([ordinary]);
  expect(softwareInstances[0].close).toHaveBeenCalledTimes(1);
  expect(softwareInstances[1].push.mock.calls).toEqual([[[high, delta]]]);
  video.close();
});
