import sha256 from 'fast-sha256';
import sodium from 'libsodium-wrappers';
import { latestExchangeVersion, SessionCipher, splitSessionKeys } from './crypto';
import { PublicKey } from './generated/message';
import { IdPk } from './generated/rendezvous';

export const passwordHashSize = 32;

export function verifyPeerId(signed: Uint8Array, key: Uint8Array, peerId: string): IdPk {
  let identity: IdPk;
  try {
    identity = IdPk.decode(sodium.crypto_sign_open(signed, key));
  } catch {
    throw new Error('The remote computer’s identity signature could not be verified');
  }
  if (identity.id !== peerId || identity.pk.length !== sodium.crypto_sign_PUBLICKEYBYTES) {
    throw new Error('The signed identity does not match the remote computer');
  }
  return identity;
}

export function rendezvousPublicKey(value: string): Uint8Array {
  try {
    const key = sodium.from_base64(value, sodium.base64_variants.ORIGINAL);
    if (key.length === sodium.crypto_sign_PUBLICKEYBYTES) return key;
  } catch {
    // Report the configured key error without exposing its value.
  }
  throw new Error('Configure a valid rendezvous server public key in Network settings');
}

export function createSessionKey(peer: IdPk): { response: PublicKey; cipher: SessionCipher } {
  const { publicKey, privateKey } = sodium.crypto_box_keypair();
  const masterKey = sodium.crypto_secretbox_keygen();
  const selected = Math.min(peer.kx_version, latestExchangeVersion);
  try {
    const response = PublicKey.fromPartial({
      asymmetric_value: publicKey,
      symmetric_value: sodium.crypto_box_easy(masterKey, new Uint8Array(sodium.crypto_box_NONCEBYTES), peer.pk, privateKey),
      kx_version: selected,
    });
    if (!selected) return { response, cipher: new SessionCipher(masterKey.slice()) };
    const { initiator, responder } = splitSessionKeys(masterKey, {
      initiatorKey: publicKey,
      responderKey: peer.pk,
      advertised: peer.kx_version,
      selected,
    });
    return { response, cipher: new SessionCipher(initiator, responder) };
  } finally {
    privateKey.fill(0);
    masterKey.fill(0);
  }
}

export function saltedPassword(value: string, salt: string): Uint8Array {
  const bytes = new TextEncoder().encode(value + salt);
  try {
    return sha256(bytes);
  } finally {
    bytes.fill(0);
  }
}

export function challengePassword(password: Uint8Array, challenge: string): Uint8Array {
  const bytes = new TextEncoder().encode(challenge);
  const input = new Uint8Array(password.length + bytes.length);
  input.set(password);
  input.set(bytes, password.length);
  try {
    return sha256(input);
  } finally {
    input.fill(0);
  }
}
