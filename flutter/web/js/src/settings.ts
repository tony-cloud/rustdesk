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

function resolveApiServer(page: Location, configured: string, custom: string): { url: string } | { error: string } {
  if (!configured && !custom) return { url: 'https://admin.rustdesk.com' };
  const error = { error: 'Invalid API server address' };
  if (configured.includes('?')) return error;
  let endpoint: URL;
  try {
    endpoint = serverAddress(configured || custom);
  } catch {
    return error;
  }
  if (configured) {
    return ['http:', 'https:'].includes(endpoint.protocol) ? { url: endpoint.href.replace(/\/$/, '') } : error;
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
  return { url: endpoint.origin };
}

export function previewApiServer(page: Location, args: string): { url: string } | { error: string } {
  const error = { error: 'Expected API and ID server addresses' };
  try {
    const values: unknown = JSON.parse(args);
    if (Array.isArray(values) && values.length === 2 && typeof values[0] === 'string' && typeof values[1] === 'string') {
      return resolveApiServer(page, values[0].trim(), values[1].trim());
    }
  } catch {
    return error;
  }
  return error;
}

export class BrowserSettings {
  private readonly changedRecentPeers = new Map<string, string>();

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
    const peers = this.object('peers');
    const previous = peers[id] as Dictionary | undefined;
    this.set('peers', JSON.stringify({ ...peers, [id]: value }));
    const owner = text(value.addressBookOwner);
    if (owner && value.addressBookAliasOwner === owner &&
      (previous?.addressBookAliasOwner !== owner || text(previous?.alias) !== text(value.alias))) {
      this.changedRecentPeers.set(id, owner);
    }
  }

  storeRecentPeer(id: string, value: Dictionary, owner: string): void {
    if (owner) value.addressBookOwner = owner;
    else delete value.addressBookOwner;
    this.setPeer(id, value);
    if (owner) this.changedRecentPeers.set(id, owner);
  }

  removePeer(id: string): void {
    const peers = this.object('peers');
    delete peers[id];
    this.set('peers', JSON.stringify(peers));
    this.changedRecentPeers.delete(id);
  }

  private recentPeerRecords() {
    const peers = Object.entries(this.object('peers'));
    return peers.flatMap(([id, value]) => {
      if (!value || typeof value !== 'object' || Array.isArray(value)) return [];
      const peer = object(value);
      if (!peer.info || typeof peer.info !== 'object' || Array.isArray(peer.info) || typeof peer.tm !== 'number') return [];
      const info = object(peer.info);
      return [{
        tm: peer.tm, id, username: text(info.username), hostname: text(info.hostname),
        platform: text(info.platform), alias: text(peer.alias), stored: peer,
      }];
    }).sort((a, b) => b.tm - a.tm);
  }

  recentPeers() {
    return this.recentPeerRecords().map(({ tm: _, stored: __, ...peer }) => peer);
  }

  drainRecentChanges(owner: string): string[] {
    const ids: string[] = [];
    for (const [id, changedOwner] of this.changedRecentPeers) {
      if (owner !== changedOwner) continue;
      ids.push(id);
      this.changedRecentPeers.delete(id);
    }
    return ids;
  }

  clearRecentChanges(): void {
    this.changedRecentPeers.clear();
  }

  recentPeersForAddressBook(owner: string, filter: string[]) {
    const ids = new Set(filter);
    if (!ids.size) this.drainRecentChanges(owner);
    return this.recentPeerRecords().flatMap(({ tm: _, stored, alias, ...peer }) => {
      if (stored.addressBookOwner !== owner || (ids.size && !ids.has(peer.id))) return [];
      const hash = text(stored.password);
      const candidate = { ...peer, alias: stored.addressBookAliasOwner === owner ? alias : '' };
      return [stored.addressBookPasswordOwner === owner && /^[A-Za-z0-9+/]{43}=$/.test(hash)
        ? { ...candidate, hash } : candidate];
    });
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
    const result = resolveApiServer(page, this.get('api-server'), rendezvous || this.get('custom-rendezvous-server'));
    return 'url' in result ? result.url : '';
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
