import { Decompress } from 'fzstd';

function verifyFrame(input: Uint8Array, maxSize: number): void {
  const view = new DataView(input.buffer, input.byteOffset, input.byteLength);
  if (input.byteLength < 6 || view.getUint32(0, true) !== 0xfd2fb528) {
    throw new Error('Invalid compressed packet');
  }
  // Peer packets are single Zstandard frames without dictionaries.
  const descriptor = input[4];
  if (descriptor & 0x0b) throw new Error('Unsupported compressed packet');
  const singleSegment = Boolean(descriptor & 0x20);
  let offset = 5;
  if (!singleSegment) {
    const window = input[offset++];
    const base = 2 ** (10 + (window >> 3));
    const windowSize = base + (base / 8) * (window & 7);
    if (windowSize > Math.max(8 * 1024 * 1024, maxSize)) throw new Error('Compressed packet window is too large');
  }
  const contentFlag = descriptor >> 6;
  const contentBytes = contentFlag ? 2 ** contentFlag : Number(singleSegment);
  if (offset + contentBytes > input.byteLength) throw new Error('Truncated compressed packet');
  let contentSize = 0n;
  for (let index = contentBytes - 1; index >= 0; index--) {
    contentSize = (contentSize << 8n) + BigInt(input[offset + index]);
  }
  if (contentBytes === 2) contentSize += 256n;
  if (contentSize > BigInt(maxSize)) throw new Error('Compressed packet exceeds its allowed size');
  offset += contentBytes;
  for (;;) {
    if (offset + 3 > input.byteLength) throw new Error('Truncated compressed packet');
    const header = input[offset] | (input[offset + 1] << 8) | (input[offset + 2] << 16);
    const type = (header >> 1) & 3;
    if (type === 3) throw new Error('Invalid compressed packet block');
    offset += 3 + (type === 1 ? 1 : header >> 3);
    if (header & 1) break;
  }
  if (descriptor & 4) offset += 4;
  if (offset !== input.byteLength) throw new Error('Invalid compressed packet length');
}

export function decompress(input: Uint8Array, maxSize: number): Uint8Array {
  verifyFrame(input, maxSize);
  let size = 0;
  const parts: Uint8Array[] = [];
  const frame = new Decompress((chunk) => {
    size += chunk.byteLength;
    if (size > maxSize) throw new Error('Compressed packet exceeds its allowed size');
    if (chunk.byteLength) parts.push(chunk);
  });
  frame.push(input, true);
  const decoded = new Uint8Array(size);
  let offset = 0;
  for (const part of parts) {
    decoded.set(part, offset);
    offset += part.byteLength;
  }
  return decoded;
}
