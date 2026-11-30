import { websocketEndpoint } from './endpoints';
import { object, serverAddress, serverOptions } from './settings';

const maxConfigBytes = 8 * 1024;
type NetworkDefaults = Record<string, string>;

export class WebNetworkConfigError extends Error {
  constructor() {
    super('Check the TcDesk Web network.json settings');
    this.name = 'WebNetworkConfigError';
  }
}

export function parseNetworkDefaults(input: string): NetworkDefaults {
  try {
    if (new TextEncoder().encode(input).length > maxConfigBytes) throw new Error();
    const config = object(JSON.parse(input));
    const defaults: NetworkDefaults = {};
    for (const [key, value] of Object.entries(config)) {
      if (!serverOptions.includes(key) || typeof value !== 'string' || value.length > 2048) throw new Error();
      if (value && key !== 'key' && key !== 'websocket-port' && (value.includes('?') || serverAddress(value).search)) throw new Error();
      defaults[key] = value.trim();
    }
    const id = defaults['custom-rendezvous-server'];
    const relay = defaults['relay-server'];
    const api = defaults['api-server'];
    const key = defaults['key'];
    const port = defaults['websocket-port'];
    if (port && (!/^\d{1,5}$/.test(port) || Number(port) < 1 || Number(port) > 65535)) throw new Error();
    if (id) websocketEndpoint(id, 'id', port);
    if (relay) websocketEndpoint(relay, 'relay', port);
    if (api) {
      const endpoint = serverAddress(api);
      const local = ['localhost', '127.0.0.1', '[::1]'].includes(endpoint.hostname);
      if (endpoint.protocol !== 'https:' && !(local && endpoint.protocol === 'http:')) throw new Error();
    }
    if ((id || key) && !/^[A-Za-z0-9+/]{43}=$/.test(key ?? '')) throw new Error();
    return defaults;
  } catch {
    throw new WebNetworkConfigError();
  }
}

export async function loadNetworkDefaults(browser: Window): Promise<NetworkDefaults> {
  const fetchConfig = new AbortController();
  const timeout = setTimeout(() => fetchConfig.abort(), 10_000);
  try {
    const url = new URL('network.json', browser.document.baseURI);
    if (url.origin !== browser.location.origin) throw new Error();
    const response = await browser.fetch(url, {
      credentials: 'omit', mode: 'same-origin', redirect: 'error', cache: 'no-cache', signal: fetchConfig.signal,
    });
    if (!response.ok || Number(response.headers.get('content-length')) > maxConfigBytes) throw new Error();
    const reader = response.body?.getReader();
    if (!reader) throw new Error();
    const bytes = new Uint8Array(maxConfigBytes);
    let length = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (length + value.length > maxConfigBytes) throw new Error();
      bytes.set(value, length);
      length += value.length;
    }
    return parseNetworkDefaults(new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, length)));
  } catch {
    throw new WebNetworkConfigError();
  } finally {
    clearTimeout(timeout);
    fetchConfig.abort();
  }
}
