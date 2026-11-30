import { serverAddress } from './settings';

const publicRendezvous = 'rs-ny.rustdesk.com';

export interface ConnectionOptions {
  rendezvous: string;
  relay: string;
  key: string;
  websocketPort: string;
}

export function websocketEndpoint(value: string, route: 'id' | 'relay', reverseProxyPort = ''): URL {
  const endpoint = serverAddress(value);
  if (!value.includes('://') && (!endpoint.port || ['21116', '21117'].includes(endpoint.port))) {
    if (reverseProxyPort && (!/^\d{1,5}$/.test(reverseProxyPort) || Number(reverseProxyPort) < 1 || Number(reverseProxyPort) > 65535)) {
      throw new Error('Invalid WebSocket port');
    }
    endpoint.port = reverseProxyPort;
  }
  if (endpoint.protocol === 'https:') endpoint.protocol = 'wss:';
  if (endpoint.protocol === 'http:') endpoint.protocol = 'ws:';
  const local = ['localhost', '127.0.0.1', '[::1]'].includes(endpoint.hostname);
  if (endpoint.protocol !== 'wss:' && (endpoint.protocol !== 'ws:' || !local)) {
    throw new Error('Use a secure WebSocket (wss://) address');
  }
  if (endpoint.pathname === '/') endpoint.pathname = `/ws/${route}`;
  return endpoint;
}

export function rendezvousEndpoint(options: ConnectionOptions): URL {
  return websocketEndpoint(options.rendezvous || publicRendezvous, 'id', options.websocketPort);
}

export function relayEndpoint(options: ConnectionOptions, rendezvous: URL, advertised: string): URL {
  if (options.relay) return websocketEndpoint(options.relay, 'relay', options.websocketPort);
  if (advertised && serverAddress(advertised).hostname !== rendezvous.hostname) {
    throw new Error('Set the public WebSocket address in Relay Server settings');
  }
  return websocketEndpoint(rendezvous.origin, 'relay');
}
