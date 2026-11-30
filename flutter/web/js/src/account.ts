import { AccountScope, type Authority } from './account_scope';
import { BrowserSettings, object, text, webDeviceName } from './settings';

const requesting = 'Requesting account auth';
const waiting = 'Waiting account auth';
const loggingIn = 'Login account auth';

interface AuthState {
  state_msg: string;
  failed_msg: string;
  url?: string;
  url_launched?: boolean;
  auth_body?: Record<string, unknown>;
}

function postpone(signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const interrupt = () => {
      clearTimeout(next);
      reject(signal.reason);
    };
    const next = setTimeout(() => {
      signal.removeEventListener('abort', interrupt);
      resolve();
    }, 1000);
    signal.addEventListener('abort', interrupt, { once: true });
    if (signal.aborted) interrupt();
  });
}

export class AccountAuth {
  private controller?: AbortController;
  private state?: AuthState;
  private attempt?: Authority;
  private popup?: Window;

  constructor(private browser: Window, private settings: BrowserSettings, private scope: AccountScope) {}

  result(): AuthState | undefined { return this.state; }

  start(provider: string, remember: boolean): void {
    this.cancel();
    const controller = new AbortController();
    this.controller = controller;
    this.state = { state_msg: requesting, failed_msg: '' };
    if (/^[\w.-]{1,100}$/.test(provider) && this.scope.authority()) {
      const popup = this.browser.open('about:blank', '_blank', 'popup,width=550,height=720');
      if (popup) {
        popup.opener = null;
        this.popup = popup;
      }
    }
    void this.run(provider, remember, controller).catch((error) => {
      if (this.controller !== controller) return;
      this.state = { state_msg: this.state?.state_msg ?? requesting, failed_msg: error instanceof Error ? error.message : String(error) };
    }).finally(() => {
      if (this.controller === controller) {
        this.controller = undefined;
        this.closePopup();
      }
    });
  }

  cancel(): void {
    this.controller?.abort();
    this.controller = undefined;
    if (this.attempt) this.scope.end(this.attempt);
    this.attempt = undefined;
    this.state = undefined;
    this.closePopup();
  }

  serverChanged(): void {
    const wasSigningIn = this.controller !== undefined;
    this.cancel();
    if (wasSigningIn) this.state = { state_msg: requesting, failed_msg: 'The account server changed. Sign in again.' };
  }

  private closePopup(): void {
    this.popup?.close();
    this.popup = undefined;
  }

  private async run(provider: string, remember: boolean, controller: AbortController): Promise<void> {
    if (!/^[\w.-]{1,100}$/.test(provider)) throw new Error('Invalid login provider');
    const authority = this.scope.begin();
    this.attempt = authority;
    const apiServer = authority.issuer;

    const uuid = this.settings.identity();
    const id = 'web';
    const signal = controller.signal;
    const timeout = setTimeout(() => controller.abort(new Error('Account authentication timed out')), 3 * 60 * 1000);
    try {
      const response = await this.browser.fetch(`${apiServer}/api/oidc/auth`, {
        method: 'POST', headers: { 'Content-Type': 'application/json' }, credentials: 'omit', redirect: 'error', signal,
        body: JSON.stringify({ op: provider, id, uuid, apiDomain: apiServer, deviceInfo: {
          os: this.browser.navigator.userAgent, type: 'Web client', name: webDeviceName(),
        } }),
      });
      const urlResult = object(await response.json());
      if (urlResult.error) throw new Error(text(urlResult.error, 'The API server refused account login'));
      const code = text(urlResult.code);
      const authorization = new URL(text(urlResult.url));
      if (!response.ok || !code || authorization.protocol !== 'https:' || authorization.username || authorization.password) {
        throw new Error('The API server returned an invalid login URL');
      }
      signal.throwIfAborted();
      if (!this.scope.isCurrent(authority)) throw new Error('The account server changed. Sign in again.');
      let url_launched = false;
      if (this.popup && !this.popup.closed) {
        try {
          this.popup.location.replace(authorization.href);
          url_launched = true;
        } catch {
          this.closePopup();
        }
      }
      this.state = { state_msg: waiting, failed_msg: '', url: authorization.href, url_launched };

      const query = new URL(`${apiServer}/api/oidc/auth-query`);
      query.search = new URLSearchParams({ code, id, uuid }).toString();
      while (!signal.aborted) {
        await postpone(signal);
        if (!this.scope.isCurrent(authority)) throw new Error('The account server changed. Sign in again.');
        let result: Record<string, unknown>;
        try {
          const poll = await this.browser.fetch(query, { redirect: 'error', credentials: 'omit', cache: 'no-store', signal });
          result = object(await poll.json());
          if (!poll.ok && !result.error) continue;
        } catch (error) {
          if (signal.aborted) throw error;
          continue;
        }
        signal.throwIfAborted();
        const error = text(result.error);
        if (error && error.includes('No authed oidc is found')) continue;
        if (error) throw new Error(error);
        if (typeof result.type === 'string' && result.user && typeof result.user === 'object') {
          if (!this.scope.isCurrent(authority)) throw new Error('The account server changed. Sign in again.');
          if (result.type === 'email_check' || result.type === 'tfa_check') {
            const user = object(result.user);
            this.scope.rememberVerification(authority, text(user.name), text(result.secret));
          }
          if (remember && result.type === 'access_token' && typeof result.access_token === 'string') {
            if (!this.scope.rememberIssued(authority, result.access_token) || !this.scope.save(result.access_token)) {
              throw new Error('The account server changed. Sign in again.');
            }

          }
          this.state = { state_msg: loggingIn, failed_msg: '', auth_body: result };
          return;
        }
      }
      signal.throwIfAborted();
    } finally {
      clearTimeout(timeout);
    }
  }
}
