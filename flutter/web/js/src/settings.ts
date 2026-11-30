import { appName } from './generated/metadata';

type Dictionary = Record<string, unknown>;

export function object(value: unknown): Dictionary {
  if (value !== null && typeof value === 'object' && !Array.isArray(value)) {
    return value as Dictionary;
  }
  throw new TypeError('Expected an object');
}

export function parseObject(input: string): Dictionary {
  return object(JSON.parse(input));
}

export function text(value: unknown, fallback = ''): string {
  return typeof value === 'string' ? value : fallback;
}

export const serverOptions = ['custom-rendezvous-server', 'relay-server', 'api-server', 'key', 'websocket-port'];
const sessionDefaults = new Map([
  ['view_style', 'original'], ['scroll_style', 'scrollauto'], ['image_quality', 'balanced'],
  ['codec-preference', 'auto'], ['custom_image_quality', '50'], ['custom-fps', '30'],
]);

export function serverAddress(input: string): URL {
  const value = input.trim();
  const withScheme = value.includes('://') ? value : `https://${
    !value.startsWith('[') && value.split(':').length > 2 ? `[${value}]` : value}`;
  const url = new URL(withScheme);
  if (!['http:', 'https:', 'ws:', 'wss:'].includes(url.protocol) || url.username || url.password || value.includes('#')) {
    throw new TypeError('Invalid server address');
  }
  return url;
}

export class BrowserSettings {
  constructor(private storage: Storage, private crypto: Crypto, private defaults: Record<string, string> = {}) {}

  get(key: string): string {
    return this.storage.getItem(key) ?? (Object.hasOwn(this.defaults, key) ? this.defaults[key] : '');
  }

  set(key: string, value: string): void {
    this.storage.setItem(key, value);
  }

  object(key: string): Dictionary {
    const value = this.get(key);
    if (!value) return {};
    try {
      return parseObject(value);
    } catch {
      console.warn(`Could not read stored ${key} settings`);
      return {};
    }
  }

  getPeer(id: string): Dictionary | undefined {
    const peers = this.object('peers');
    if (!Object.hasOwn(peers, id)) return undefined;
    const peer = peers[id];
    if (peer && typeof peer === 'object' && !Array.isArray(peer)) return object(peer);
  }

  setPeer(id: string, value: Dictionary): void {
    this.set('peers', JSON.stringify({ ...this.object('peers'), [id]: value }));
  }

  removePeer(id: string): void {
    const peers = this.object('peers');
    delete peers[id];
    this.set('peers', JSON.stringify(peers));
  }

  recentPeers() {
    const peers = Object.entries(this.object('peers'));
    return peers.flatMap(([id, value]) => {
      if (!value || typeof value !== 'object' || Array.isArray(value)) return [];
      const peer = object(value);
      if (!peer.info || typeof peer.info !== 'object' || Array.isArray(peer.info) || typeof peer.tm !== 'number') return [];
      const info = object(peer.info);
      return [{
        tm: peer.tm, id, username: text(info.username), hostname: text(info.hostname),
        platform: text(info.platform), alias: text(peer.alias),
      }];
    }).sort((a, b) => b.tm - a.tm).map(({ tm: _, ...peer }) => peer);
  }

  favorites(): string[] {
    try {
      const value: unknown = JSON.parse(this.get('fav') || '[]');
      if (Array.isArray(value) && value.every((id) => typeof id === 'string')) return value;
    } catch {
      console.warn('Could not read stored favorite peers');
    }
    return [];
  }

  userDefault(key: string): string {
    return text(this.object('user-default-options')[key], sessionDefaults.get(key));
  }

  identity(): string {
    const saved = this.get('web-device-uuid');
    if (saved) return saved;
    const bytes = this.crypto.getRandomValues(new Uint8Array(32));
    const uuid = btoa(String.fromCharCode(...bytes));
    this.set('web-device-uuid', uuid);
    return uuid;
  }

  apiServer(page: Location, rendezvous = ''): string {
    const configured = this.get('api-server');
    if (configured.includes('?')) return '';
    const custom = rendezvous || this.get('custom-rendezvous-server');
    if (!configured && !custom) return 'https://admin.rustdesk.com';
    let endpoint: URL;
    try {
      endpoint = serverAddress(configured || custom);
    } catch {
      return '';
    }
    if (configured) {
      return ['http:', 'https:'].includes(endpoint.protocol) ? endpoint.href.replace(/\/$/, '') : '';
    }
    if (page.protocol !== 'https:' && endpoint.protocol !== 'wss:') {
      endpoint.protocol = 'http:';
      endpoint.port = String(endpoint.port ? Number(endpoint.port) - 2 : 21114);
    } else if (endpoint.protocol === 'wss:') {
      endpoint.protocol = 'https:';
    } else {
      endpoint.protocol = 'https:';
      if (endpoint.port === '21116') endpoint.port = '';
    }
    return endpoint.origin;
  }
}

export function browserPlatform(userAgent: string): string {
  if (/Android/i.test(userAgent)) return 'Android';
  if (/iPhone|iPad|iPod/i.test(userAgent)) return 'iOS';
  if (/Windows/i.test(userAgent)) return 'Windows';
  if (/Macintosh|Mac OS/i.test(userAgent)) return 'Mac OS';
  if (/Linux/i.test(userAgent)) return 'Linux';
  return 'Unknown OS';
}

export function webDeviceName(): string {
  return `${appName} Web`;
}
