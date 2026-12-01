export const wireCodecs = ['vp8s', 'vp9s', 'av1s', 'h264s', 'h265s'] as const;
export type WireCodec = typeof wireCodecs[number];
export type TrueColorCodec = 'vp9s' | 'av1s';
export type VideoChroma = '4:2:0' | '4:4:4' | '-';

export interface DecoderCapabilities {
  ordinary: Set<WireCodec>;
  i444: Set<TrueColorCodec>;
}

export interface VideoCapabilities {
  native: DecoderCapabilities;
  software: DecoderCapabilities;
}

export function emptyDecoders(): DecoderCapabilities {
  return { ordinary: new Set(), i444: new Set() };
}

export function codecLabel(codec: WireCodec): string {
  return codec.slice(0, -1).toUpperCase();
}

export function supportsCodec({ native, software }: VideoCapabilities, codec: WireCodec): boolean {
  return native.ordinary.has(codec) || software.ordinary.has(codec);
}

export function supportsTrueColor({ native, software }: VideoCapabilities, codec: TrueColorCodec): boolean {
  return native.i444.has(codec) || software.i444.has(codec);
}

export function nativeChroma(format: string | null): VideoChroma {
  if (format === 'I444' || format === 'I444A' || format === 'I444P10' || format === 'I444P12') return '4:4:4';
  if (format === 'I420' || format === 'I420A' || format === 'I420P10' || format === 'I420P12' || format === 'NV12') return '4:2:0';
  return '-';
}

export function fromBase64(base64: string): Uint8Array<ArrayBuffer> {
  return Uint8Array.from(atob(base64), (character) => character.charCodeAt(0));
}

export const codecProfiles: Record<WireCodec, string> = {
  vp8s: 'vp8',
  vp9s: 'vp09.00.41.08',
  av1s: 'av01.0.08M.08',
  h264s: 'avc1.42E01F',
  h265s: 'hev1.1.6.L93.B0',
};

interface StreamProfile {
  config: string;
  i444?: TrueColorCodec;
}

export function streamProfile(codec: WireCodec, data: Uint8Array): StreamProfile | undefined {
  if (codec === 'vp9s') {
    const first = data[0];
    if ((first >> 6) !== 2) return;
    const profile = ((first >> 5) & 1) | ((first >> 3) & 2);
    if ((first & (profile === 3 ? 6 : 12)) !== 0) return;
    if (profile === 1) return { config: 'vp09.01.41.08.03.01.01.01.00', i444: codec };
    if (profile === 0) return { config: codecProfiles[codec] };
    if (data.length < 5) return;
    const depth = data[4] & (profile === 3 ? 64 : 128) ? 12 : 10;
    return { config: `vp09.0${profile}.41.${depth}` };
  }
  if (codec === 'av1s') return av1Profile(data);
  if (codec === 'h264s' || codec === 'h265s') {
    const config = annexBProfile(data, codec);
    return config ? { config } : undefined;
  }
  return { config: codecProfiles[codec] };
}

const headerLimit = 64 * 1024;

function av1Profile(data: Uint8Array): StreamProfile | undefined {
  const limit = Math.min(data.length, headerLimit);
  for (let offset = 0; offset < limit;) {
    const header = data[offset++];
    if (header & 0x81) return;
    if (header & 4) ++offset;
    let size = data.length - offset;
    if (header & 2) {
      size = 0;
      for (let index = 0; ; ++index) {
        if (offset >= limit || index === 8) return;
        const byte = data[offset++];
        size += (byte & 127) * 128 ** index;
        if (!(byte & 128)) break;
      }
    }
    if (size > data.length - offset) return;
    if ((header >> 3) === 1) return av1Sequence(data.subarray(offset, Math.min(offset + size, limit)));
    offset += size;
  }
}

function av1Sequence(data: Uint8Array): StreamProfile | undefined {
  let position = 0;
  const read = (bits: number) => {
    let value = 0;
    for (let n = 0; n < bits; ++n, ++position) {
      value = value * 2 + ((data[position >> 3] >> (7 - (position & 7))) & 1);
    }
    return value;
  };
  const profile = read(3);
  read(1); // still_picture
  const reduced = read(1);
  if (!reduced) {
    if (read(1)) {
      position += 64;
      if (read(1)) {
        let zeroes = 0;
        while (zeroes < 32 && !read(1)) ++zeroes;
        if (zeroes < 32) position += zeroes;
      }
      if (read(1)) position += 47;
    }
    position += 18; // initial_display_delay_present_flag, operating_points_cnt_minus_1, operating_point_idc[0]
  }
  const level = read(5);
  const tier = !reduced && level > 7 && read(1) ? 'H' : 'M';
  if (position > data.length * 8 || profile > 2 || level > 23) return;
  const base = `av01.${profile}.${String(level).padStart(2, '0')}${tier}.08`;
  return profile === 1 ? { config: `${base}.0.000.01.01.01.0`, i444: 'av1s' } : { config: base };
}

function annexBProfile(data: Uint8Array, codec: 'h264s' | 'h265s'): string | undefined {
  for (let i = 0; i + 6 < Math.min(data.length, headerLimit); i++) {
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
      if (fields.length < 11) return;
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
}
