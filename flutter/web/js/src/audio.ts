import type { AudioFormat } from './generated/message';
import { opusHeader, SoftwareAudio } from './software_decode';

const maxAudioBehind = 0.25;
const maxEncodedOpusBytes = 64 * 1024;

function decoderConfig(format: AudioFormat): AudioDecoderConfig {
  return { codec: 'opus', numberOfChannels: format.channels, sampleRate: format.sample_rate, description: opusHeader(format) };
}

export async function probeOpus(): Promise<boolean> {
  if (typeof AudioDecoder !== 'function' || typeof AudioContext !== 'function') return false;
  try {
    return (await AudioDecoder.isConfigSupported(decoderConfig({ channels: 2, sample_rate: 48_000 }))).supported === true;
  } catch {
    return false;
  }
}

export class BrowserAudio {
  private context?: AudioContext;
  private decoder?: AudioDecoder;
  private software?: SoftwareAudio;
  private nextTime = 0;
  private sequence = 0;
  private sources = new Set<AudioBufferSourceNode>();
  private readonly listeners = new AbortController();
  private notified = false;

  constructor(
    browser: Window, private native: boolean, private softwareAvailable: boolean,
    private enabled: () => boolean, private notify: (text: string) => void,
  ) {
    const options = { capture: true, signal: this.listeners.signal };
    const resume = () => {
      if (this.context?.state === 'suspended') {
        void this.context.resume().catch(() => this.fail('Click the remote session to enable audio playback'));
      }
    };
    browser.addEventListener('pointerup', resume, options);
    browser.addEventListener('keydown', resume, options);
  }

  format(format: AudioFormat): void {
    this.clear();
    if (format.channels < 1 || format.channels > 2 || format.sample_rate < 8000 || format.sample_rate > 48_000) {
      this.fail('The audio format is unsupported by this browser');
      return;
    }
    try {
      this.context ??= new AudioContext({ latencyHint: 'interactive' });
      if (!this.native && this.softwareAvailable) {
        this.openSoftware(format);
        return;
      }
      const decoder = new AudioDecoder({
        output: (data) => {
          try {
            if (this.decoder === decoder && this.enabled()) this.play(data);
          } finally {
            data.close();
          }
        },
        error: () => {
          if (this.decoder === decoder) {
            this.clear();
            if (this.softwareAvailable) this.openSoftware(format);
            else this.fail('The browser could not decode remote audio');
          }
        },
      });
      this.decoder = decoder;
      decoder.configure(decoderConfig(format));
    } catch (error) {
      this.clear();
      if (this.softwareAvailable && this.context) this.openSoftware(format);
      else this.fail(error instanceof Error ? error.message : 'Could not open the audio decoder');
    }
  }

  push(packet: Uint8Array): void {
    if (!this.enabled() || !packet.length || packet.length > maxEncodedOpusBytes) return;
    if (this.software) { this.software.push(new Uint8Array(packet)); return; }
    const decoder = this.decoder;
    if (!decoder || decoder.state !== 'configured' || decoder.decodeQueueSize >= 12) return;
    try {
      decoder.decode(new EncodedAudioChunk({ type: 'key', timestamp: this.sequence++, data: new Uint8Array(packet) }));
    } catch (error) {
      this.fail(error instanceof Error ? error.message : 'Could not decode audio packet');
    }
  }

  clear(): void {
    if (this.decoder && this.decoder.state !== 'closed') this.decoder.close();
    this.decoder = undefined;
    this.software?.close();
    this.software = undefined;
    for (const source of this.sources) source.stop();
    this.sources.clear();
    this.nextTime = 0;
    this.sequence = 0;
    this.notified = false;
  }

  close(): void {
    this.listeners.abort();
    this.clear();
    void this.context?.close().catch(() => this.fail('Could not close the browser audio device'));
    this.context = undefined;
  }

  private play(data: AudioData): void {
    const context = this.context;
    if (!context) return;
    if (context.state !== 'running') {
      this.fail('Click the remote session to enable audio playback');
      return;
    }
    const now = context.currentTime;
    if (this.nextTime > now + maxAudioBehind) return;
    if (this.nextTime <= now) this.nextTime = now + 0.035;
    const buffer = context.createBuffer(data.numberOfChannels, data.numberOfFrames, data.sampleRate);
    for (let channel = 0; channel < data.numberOfChannels; ++channel) {
      data.copyTo(buffer.getChannelData(channel), { planeIndex: channel, format: 'f32-planar' });
    }
    this.schedule(context, buffer);
  }

  private openSoftware(format: AudioFormat): void {
    this.software = new SoftwareAudio(format, (planes, sampleRate) => {
      if (!this.enabled()) return;
      const context = this.context;
      if (!context || context.state !== 'running') {
        this.fail('Click the remote session to enable audio playback');
        return;
      }
      if (!planes.length || !planes[0].length || this.nextTime > context.currentTime + maxAudioBehind) return;
      const buffer = context.createBuffer(planes.length, planes[0].length, sampleRate);
      planes.forEach((data, channel) => buffer.getChannelData(channel).set(data));
      this.schedule(context, buffer);
    }, (message) => this.fail(message));
  }

  private schedule(context: AudioContext, buffer: AudioBuffer): void {
    if (this.nextTime <= context.currentTime) this.nextTime = context.currentTime + 0.035;
    const source = context.createBufferSource();
    source.buffer = buffer;
    source.connect(context.destination);
    this.sources.add(source);
    source.addEventListener('ended', () => { this.sources.delete(source); source.disconnect(); }, { once: true });
    source.start(this.nextTime);
    this.nextTime += buffer.duration;
  }

  private fail(text: string): void {
    if (this.notified) return;
    this.notified = true;
    this.notify(text);
  }
}
