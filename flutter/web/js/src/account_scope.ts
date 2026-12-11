import sha256 from 'fast-sha256';
import { ConnectionOptions, rendezvousEndpoint } from './endpoints';
import { BrowserSettings } from './settings';

export interface Authority {
  issuer: string;
  rendezvous: string;
  key: string;
}

interface Credential extends Authority {
  token: string;
}

const scopedKey = 'web-account-credential';
const legacyKey = 'option:local:access_token';
const userKey = 'option:local:user_info';

function validToken(value: unknown): value is string {
  return typeof value === 'string' && /^[\x21-\x7e]{1,8192}$/.test(value);
}

function sameAuthority(first: Authority | undefined, second: Authority | undefined): boolean {
  return !!first && !!second && first.issuer === second.issuer &&
    first.rendezvous === second.rendezvous && first.key === second.key;
}

export class AccountScope {
  private pending?: Credential;
  private attempt?: Authority;
  private verification?: { authority: Authority; username: string; secret: string };
  private generation = 0;
  private boundary: string;

  constructor(
    private settings: BrowserSettings, private page: Location, private network: () => ConnectionOptions,
    private onChanged: (external: boolean) => void = () => {},
  ) {
    if (!this.token()) {
      this.clearDerivedStorage();
      this.settings.set(scopedKey, '');
      this.settings.set(legacyKey, '');
    }
    this.boundary = this.currentBoundary();
  }

  get revision(): number {
    const current = this.currentBoundary();
    if (this.boundary !== current) {
      this.boundary = current;
      this.cancelAttempt();
      this.onChanged(true);
    }
    return this.generation;
  }

  private currentBoundary(): string {
    return JSON.stringify([this.authority(), this.token()]);
  }

  private publishTransition(): void {
    this.boundary = this.currentBoundary();
    this.onChanged(false);
  }

  private clearDerivedStorage(): void {
    for (const key of [userKey, 'option:local:verifier', 'ab', 'group']) this.settings.set(key, '');
  }

  authority(): Authority | undefined {
    const options = this.network();
    const issuer = this.settings.apiServer(this.page, options.rendezvous);
    try {
      const api = new URL(issuer);
      const local = ['localhost', '127.0.0.1', '[::1]'].includes(api.hostname);
      if (api.href.includes('?') || (api.protocol !== 'https:' && !(local && api.protocol === 'http:'))) return;
      return { issuer: api.href.replace(/\/$/, ''), rendezvous: rendezvousEndpoint(options).href, key: options.key };
    } catch {
      return;
    }
  }

  begin(): Authority {
    const authority = this.authority();
    if (!authority) throw new Error('Configure a secure account server in Network settings');
    this.cancelAttempt();
    this.attempt = authority;
    return authority;
  }

  matches(authority: Authority | undefined): boolean {
    return sameAuthority(authority, this.authority());
  }

  isCurrent(attempt: Authority): boolean {
    void this.revision;
    return this.attempt === attempt && this.matches(attempt);
  }

  end(attempt: Authority): void {
    if (this.attempt === attempt) this.cancelAttempt();
  }

  cancelAttempt(): void {
    this.attempt = undefined;
    this.pending = undefined;
    this.verification = undefined;
    ++this.generation;
  }

  rememberVerification(authority: Authority, username: string, secret: string): void {
    if (this.isCurrent(authority)) this.verification = { authority, username, secret };
  }

  verificationAttempt(username: string, secret: string): Authority | undefined {
    const verification = this.verification;
    if (verification && verification.username === username && verification.secret === secret && this.isCurrent(verification.authority)) {
      return verification.authority;
    }
  }

  rememberIssued(authority: Authority, token: unknown): boolean {
    if (!validToken(token) || !this.isCurrent(authority)) return false;
    this.pending = { ...authority, token };
    return true;
  }

  save(token: string): boolean {
    void this.revision;
    if (!token) {
      this.clear();
      return true;
    }
    const current = this.authority();
    const pending = this.pending;
    if (!pending || pending.token !== token || !sameAuthority(pending, current)) return false;
    this.clearDerivedStorage();
    this.settings.set(scopedKey, JSON.stringify(pending));
    this.settings.set(legacyKey, '');
    this.cancelAttempt();
    this.publishTransition();
    return true;
  }

  applyHandoff(authority: Authority, token: unknown): boolean {
    void this.revision;
    if (!validToken(token) || !sameAuthority(authority, this.authority())) return false;
    this.clearDerivedStorage();
    this.settings.set(scopedKey, JSON.stringify({ ...authority, token }));
    this.settings.set(legacyKey, '');
    this.cancelAttempt();
    this.publishTransition();
    return true;
  }

  token(): string {
    const { token, issuer, rendezvous, key } = this.settings.object(scopedKey);
    if (!validToken(token) || typeof issuer !== 'string' || typeof rendezvous !== 'string' || typeof key !== 'string') return '';
    return sameAuthority({ issuer, rendezvous, key }, this.authority()) ? token : '';
  }

  rendezvousToken(socket: URL): string {
    return socket.protocol === 'wss:' && this.authority()?.rendezvous === socket.href ? this.token() : '';
  }

  recentPeerOwner(): string {
    const token = this.token();
    if (!token) return '';
    const identity = new TextEncoder().encode(JSON.stringify([this.authority(), token]));
    try {
      return btoa(String.fromCharCode(...sha256(identity)));
    } finally {
      identity.fill(0);
    }
  }

  clearOnChange(previous: Authority | undefined): boolean {
    const next = this.authority();
    if ((!previous && !next) || sameAuthority(previous, next)) return false;
    this.clear();
    return true;
  }

  clear(): void {
    this.cancelAttempt();
    this.clearDerivedStorage();
    this.settings.set(scopedKey, '');
    this.settings.set(legacyKey, '');
    this.publishTransition();
  }

  requireIssuer(url: URL, authority: Authority | undefined): asserts authority is Authority {
    if (!authority || url.username || url.password || url.hash || !url.href.startsWith(`${authority.issuer}/api/`)) {
      throw new Error('The account server changed. Sign in again.');
    }
  }
}
