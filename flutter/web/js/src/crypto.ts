export let sodium: typeof import('libsodium-wrappers');
let ready: Promise<void> | undefined;

export function cryptoReady(): Promise<void> {
  return ready ??= import('libsodium-wrappers').then(async ({ default: library }) => {
    await library.ready;
    sodium = library;
  }).catch((cause) => {
    ready = undefined;
    throw new Error('Could not load session encryption. Reload the page and try again.', { cause });
  });
}

export const latestExchangeVersion = 1;

export interface KeyTranscript {
  initiatorKey: Uint8Array;
  responderKey: Uint8Array;
  advertised: number;
  selected: number;
}

const splitContext = new TextEncoder().encode('rdkx-spl');

export function splitSessionKeys(key: Uint8Array, transcript: KeyTranscript) {
  const { initiatorKey, responderKey, advertised, selected } = transcript;
  const publicKeySize = sodium.crypto_box_PUBLICKEYBYTES;
  if (initiatorKey.length !== publicKeySize || responderKey.length !== publicKeySize) {
    throw new Error('Invalid key exchange public key length');
  }

  const input = new Uint8Array(splitContext.length + 9 + 2 * publicKeySize);
  const direction = splitContext.length;
  const versions = new DataView(input.buffer, direction + 1, 8);
  input.set(splitContext);
  versions.setUint32(0, advertised, true);
  versions.setUint32(4, selected, true);
  input.set(initiatorKey, direction + 9);
  input.set(responderKey, direction + 9 + publicKeySize);
  const derive = (role: number) => {
    input[direction] = role;
    return sodium.crypto_generichash(sodium.crypto_secretbox_KEYBYTES, input, key);
  };
  return { initiator: derive(1), responder: derive(2) };
}

function nonce(sequence: bigint): Uint8Array {
  if (sequence > 0xffffffffffffffffn) throw new Error('Session nonce exhausted');
  const bytes = new Uint8Array(sodium.crypto_secretbox_NONCEBYTES);
  new DataView(bytes.buffer).setBigUint64(0, sequence, true);
  return bytes;
}

export class SessionCipher {
  private sendSequence = 0n;
  private receiveSequence = 0n;

  constructor(private sendKey: Uint8Array, private receiveKey = sendKey) {}

  seal(packet: Uint8Array): Uint8Array {
    return sodium.crypto_secretbox_easy(packet, nonce(++this.sendSequence), this.sendKey);
  }

  open(packet: Uint8Array): Uint8Array {
    return sodium.crypto_secretbox_open_easy(packet, nonce(++this.receiveSequence), this.receiveKey);
  }

  close(): void {
    this.sendKey.fill(0);
    this.receiveKey.fill(0);
  }
}
