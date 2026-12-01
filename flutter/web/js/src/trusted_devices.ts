type Generation = { generation: string; key?: CryptoKey };
type SealedGrant = { iv: Uint8Array<ArrayBuffer>; ciphertext: ArrayBuffer };
const stateKey = 'wrapping-key';

function openStore(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open('rustdesk-trusted-devices-v2', 1);
    let blocked = false;
    request.onblocked = () => {
      blocked = true;
      reject(new Error('Trusted-device storage is blocked'));
    };
    request.onupgradeneeded = () => {
      request.result.createObjectStore('meta');
      request.result.createObjectStore('grants');
    };
    request.onerror = () => reject(request.error);
    request.onsuccess = () => {
      if (blocked) request.result.close();
      else resolve(request.result);
    };
  });
}

async function withState<T>(mode: IDBTransactionMode,
  action: (tx: IDBTransaction, state: Generation, result: (value: T) => void) => void): Promise<T> {
  const db = await openStore();
  try {
    return await new Promise<T>((resolve, reject) => {
      const tx = db.transaction(['meta', 'grants'], mode);
      let value: T;
      tx.oncomplete = () => resolve(value);
      tx.onabort = () => reject(tx.error ?? new Error('Trusted-device transaction cancelled'));
      const read = tx.objectStore('meta').get(stateKey);
      read.onsuccess = () => {
        try {
          action(tx, read.result ?? { generation: '' }, (result) => { value = result; });
        } catch (error) {
          tx.abort();
          reject(error);
        }
      };
    });
  } finally {
    db.close();
  }
}

export interface BrowserGrant {
  withCredential: (password: boolean, current: () => boolean,
    send: (supported: boolean, token?: Uint8Array) => void) => Promise<void>;
  save: (token: Uint8Array, current: () => boolean) => Promise<boolean>;
}

export async function browserGrant(origin: string, rendezvous: string, root: Uint8Array, id: string,
  peer: Uint8Array, owner: string, current: () => boolean): Promise<BrowserGrant | undefined> {
  try {
    if (!current()) return;
    const initial = await withState<Generation>('readonly', (_, state, result) => result(state));
    if (!current()) return;
    if (!initial.key) {
      // Generate outside the transaction. The transaction chooses the first committed candidate across tabs.
      const key = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
      await withState('readwrite', (tx, state) => {
        if (current() && state.generation === initial.generation && !state.key) {
          tx.objectStore('meta').put({ generation: state.generation, key }, stateKey);
        }
      });
    }
    const { generation, key } = await withState<Generation>('readonly', (_, state, result) => result(state));
    if (!current() || generation !== initial.generation || !key || key.extractable ||
      key.algorithm.name !== 'AES-GCM' || (key.algorithm as AesKeyAlgorithm).length !== 256) return;
    const base64 = (bytes: Uint8Array) => btoa(String.fromCharCode(...bytes));
    const scope = JSON.stringify([1, origin, rendezvous, base64(root), id, base64(peer),
      owner ? ['account', owner] : ['guest']]);
    const additionalData = new TextEncoder().encode(scope);
    const parameters = (iv: Uint8Array<ArrayBuffer>) => ({ name: 'AES-GCM', iv, additionalData, tagLength: 128 });
    const nonce = () => crypto.getRandomValues(new Uint8Array(12));
    const probe = parameters(nonce());
    await crypto.subtle.decrypt(probe, key, await crypto.subtle.encrypt(probe, key, new Uint8Array()));
    if (!current()) return;
    return {
      async withCredential(password, current, send) {
        let token: Uint8Array<ArrayBuffer> | undefined;
        let sent = false;
        try {
          if (password && current()) {
            const stored = await withState<SealedGrant | undefined>('readonly', (tx, state, result) => {
              if (generation !== state.generation || !current()) return;
              const read = tx.objectStore('grants').get(scope);
              read.onsuccess = () => result(read.result);
            });
            if (stored && current()) {
              token = new Uint8Array(await crypto.subtle.decrypt(parameters(stored.iv), key, stored.ciphertext));
              if (token.length !== 32) throw new Error('Invalid trusted-device credential');
            }
          }
          // Serialize the final generation check and dispatch with any Forget transaction.
          await withState('readonly', (_, state) => {
            if (!current()) return;
            sent = true;
            const supported = generation === state.generation && !!state.key;
            send(supported, supported ? token : undefined);
          });
        } catch (error) {
          if (sent) throw error;
          if (current()) send(false);
        } finally {
          token?.fill(0);
        }
      },
      async save(token, current) {
        if (token.length !== 32 || !current()) return false;
        try {
          const iv = nonce();
          const input = token.slice();
          const encrypted = crypto.subtle.encrypt(parameters(iv), key, input);
          input.fill(0);
          const ciphertext = await encrypted;
          return await withState<boolean>('readwrite', (tx, state, result) => {
            const allowed = current() && generation === state.generation && !!state.key;
            if (allowed) tx.objectStore('grants').put({ iv, ciphertext }, scope);
            result(allowed);
          });
        } catch {
          return false;
        }
      },
    };
  } catch {
    return;
  }
}

export function forgetBrowserGrants(): Promise<void> {
  return withState('readwrite', (tx) => {
    tx.objectStore('grants').clear();
    tx.objectStore('meta').put({ generation: crypto.randomUUID() }, stateKey);
  });
}
