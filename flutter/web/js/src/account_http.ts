import { AccountScope, type Authority } from './account_scope';
import { object, parseObject, text } from './settings';

export interface AccountResponse {
  status_code: number;
  headers: Record<string, string>;
  body: string;
  revision: number;
}

const accountChanged = 'The account server changed. Sign in again.';

export class AccountHttp {
  constructor(private browser: Window, private scope: AccountScope) {}

  async request(payload: Record<string, unknown>): Promise<AccountResponse> {
    const url = new URL(text(payload.url));
    const method = text(payload.method).toUpperCase();
    const headers = new Headers(parseObject(text(payload.header)) as Record<string, string>);
    const authority = this.scope.authority();
    this.scope.requireIssuer(url, authority);
    if (!['GET', 'POST', 'PUT', 'DELETE'].includes(method)) throw new Error('Unsupported account request');
    if (text(payload.revision) !== String(this.scope.revision)) throw new Error(accountChanged);

    let attempt: Authority | undefined;
    let token: string | undefined;
    if (payload.login === true) {
      if (method !== 'POST' || url.href !== `${authority.issuer}/api/login`) throw new Error(accountChanged);
      attempt = this.loginAttempt(parseObject(text(payload.body)));
    } else {
      token = this.scope.token();
      if (!token || headers.get('authorization') !== `Bearer ${token}`) throw new Error('Sign in to your account again');
    }
    const revision = this.scope.revision;
    const current = () => this.scope.revision === revision && this.scope.matches(authority) &&
      (attempt ? this.scope.isCurrent(attempt) : this.scope.token() === token);
    const abort = new AbortController();
    const timeout = setTimeout(() => abort.abort(), 30_000);
    try {
      let response: Response;
      let body: string;
      try {
        response = await this.browser.fetch(url, {
          method, headers, body: method === 'GET' || payload.body == null ? undefined : text(payload.body),
          credentials: 'omit', redirect: 'error', cache: 'no-store', signal: abort.signal,
        });
        body = await response.text();
      } catch {
        if (!current()) throw new Error(accountChanged);
        throw new Error(abort.signal.aborted ? 'The API server did not respond in time' :
          'Could not reach the API server. Check its certificate and allowed Web origin.');
      }
      if (!current()) throw new Error(accountChanged);
      if (attempt && response.ok) this.acceptLogin(attempt, body);
      return { status_code: response.status, headers: Object.fromEntries(response.headers.entries()), body, revision };
    } finally {
      clearTimeout(timeout);
    }
  }

  private loginAttempt(request: Record<string, unknown>): Authority {
    if (request.type === 'email_code' || request.type === 'tfa_code' ||
      'verificationCode' in request || 'tfaCode' in request || 'secret' in request) {
      const attempt = this.scope.verificationAttempt(text(request.username), text(request.secret));
      if (!attempt) throw new Error(accountChanged);
      return attempt;
    }
    return this.scope.begin();
  }

  private acceptLogin(attempt: Authority, body: string): void {
    let result: Record<string, unknown>;
    try {
      result = parseObject(body);
    } catch {
      throw new Error('The API server returned an invalid login response');
    }
    if (result.type === 'access_token' && !this.scope.rememberIssued(attempt, result.access_token)) {
      throw new Error('The API server returned an invalid account token');
    }
    if (result.type === 'email_check' || result.type === 'tfa_check') {
      const user = result.user && typeof result.user === 'object' ? object(result.user) : {};
      this.scope.rememberVerification(attempt, text(user.name), text(result.secret));
    }
  }
}
