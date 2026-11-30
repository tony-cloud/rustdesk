import { decompress } from './compression';
import type { CursorData } from './generated/message';

type ShapeCallback = (hotx: number, hoty: number, width: number, height: number, pixels: Uint8Array | null) => void;
type CursorBridge = Window & { onCursorData?: (id: string, ...shape: Parameters<ShapeCallback>) => void };
const maxCursorSize = 16 * 1024 * 1024;

export class CursorShapes {
  private readonly cache = new Map<string, CursorData>();
  private bytes = 0;

  constructor(private browser: CursorBridge, private request: (id: bigint) => void) {}

  add(shape: CursorData): void {
    const { id, hotx, hoty, width, height, colors } = shape;
    if (width <= 0 || height <= 0 || width > 1024 || height > 1024 ||
      hotx < 0 || hoty < 0 || hotx >= width || hoty >= height) return;
    const size = width * height * 4;
    let pixels: Uint8Array;
    try {
      pixels = decompress(colors, size);
    } catch (error) {
      console.debug('Could not read a remote cursor shape', error);
      return;
    }
    if (pixels.length !== size) return;
    const key = String(id);
    this.evict(key);
    while (this.bytes + pixels.length > maxCursorSize) {
      const oldest = this.cache.keys().next().value;
      if (oldest === undefined) break;
      this.evict(oldest);
    }
    this.cache.set(key, { ...shape, colors: pixels });
    this.bytes += pixels.length;
    this.browser.onCursorData?.(key, hotx, hoty, width, height, pixels);
  }

  get(id: string, callback: ShapeCallback): void {
    const shape = this.cache.get(id);
    if (shape) {
      callback(shape.hotx, shape.hoty, shape.width, shape.height, shape.colors);
    } else {
      callback(0, 0, 0, 0, null);
      if (/^\d{1,20}$/.test(id) && BigInt(id) <= 0xffffffffffffffffn) this.request(BigInt(id));
    }
  }

  close(): void {
    this.cache.clear();
    this.bytes = 0;
  }

  private evict(id: string): void {
    const old = this.cache.get(id);
    if (!old) return;
    this.cache.delete(id);
    this.bytes -= old.colors.length;
  }
}
