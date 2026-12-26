import sha256 from 'fast-sha256';
import sodium from 'libsodium-wrappers';
import type { AccountHttp } from './account_http';
import type { AccountScope } from './account_scope';
import type { LoginRequest } from './generated/message';
import type { IdPk } from './generated/rendezvous';
import { object, parseObject, text } from './settings';

const uuid = /^[a-f\d]{8}(?:-[a-f\d]{4}){3}-[a-f\d]{12}$/;
const maxBytes = 32 * 1024;
const grantLifetimeSeconds = 30;
// Allow ten minutes of clock skew and 30 seconds in transit. The authority enforces expiry and single use.
const grantToleranceSeconds = 600 + 30;

function base64(bytes: Uint8Array): string {
  return sodium.to_base64(bytes, sodium.base64_variants.ORIGINAL);
}

function modeScope(login: LoginRequest) {
  let mode = 'desktop';
  let resources: unknown[] = [];
  switch (login.union?.$case) {
    case undefined: break;
    case 'file_transfer': mode = 'files'; break;
    case 'terminal':
      mode = 'terminal';
      resources = [login.union.value.service_id];
      break;
    case 'view_camera': {
      const kvm = login.union.value.hardware_kvm;
      mode = kvm ? 'kvm' : 'camera';
      if (kvm) resources = [kvm.version, kvm.request_input];
      break;
    }
    default: throw new Error('Unsupported managed login mode');
  }
  const scope = JSON.stringify([mode, login.os_login?.username ?? '', resources]);
  return { mode, scope: sodium.to_base64(sha256(sodium.from_string(scope)), sodium.base64_variants.URLSAFE_NO_PADDING) };
}

function controllerProof(challenge: string, login: LoginRequest) {
  const client = sodium.crypto_sign_keypair();
  const proof = sodium.crypto_sign_keypair();
  try {
    const payload = JSON.stringify({
      challenge, client_id: login.my_id, client_public_key: base64(client.publicKey),
      proof_public_key: base64(proof.publicKey), session_id: String(login.session_id),
      ...modeScope(login), action: 'use', destination: 'account', management_id: null,
    });
    const sign = (name: string, key: Uint8Array) =>
      base64(sodium.crypto_sign_detached(`TcDesk/remember/v2/${name}\0${payload}`, key));
    return {
      attempt: { payload: base64(sodium.from_string(payload)), signature: sign('controller', proof.privateKey) },
      registration_signature: sign('registration', client.privateKey),
    };
  } finally {
    client.privateKey.fill(0);
    proof.privateKey.fill(0);
  }
}

export class ManagedLogin {
  constructor(private scope: AccountScope, private http: AccountHttp, private revision: number) {}

  current(): boolean { return this.scope.revision === this.revision && !!this.scope.token(); }

  async prepare(challenge: string, peer: IdPk, login: LoginRequest) {
    const issuer = this.scope.authority()?.issuer;
    if (!issuer?.startsWith('https://') || new URL(issuer).origin !== issuer || !this.current() ||
      !challenge.startsWith('TC2.') || challenge.length > 4 + Math.ceil(maxBytes * 4 / 3)) return;
    const variant = sodium.base64_variants.URLSAFE_NO_PADDING;
    const offer = parseObject(sodium.to_string(sodium.from_base64(challenge.slice(4), variant)));
    if (offer.authority !== issuer || offer.peer_id !== peer.id || login.username !== peer.id ||
      offer.peer_public_key !== base64(peer.pk) ||
      !text(offer.enrollment_id) || !uuid.test(text(offer.peer_guid)) ||
      sodium.from_base64(text(offer.nonce), variant).length !== 32 || Object.keys(offer).length !== 6) return;

    const proof = controllerProof(challenge, login);
    const response = await this.http.request({
      url: `${issuer}/api/policy/v2/remembered/account`, method: 'POST', revision: String(this.revision),
      header: JSON.stringify({ 'Content-Type': 'application/json', Authorization: `Bearer ${this.scope.token()}` }),
      body: JSON.stringify({ operation: 'managed', proof }),
    });
    if (response.status_code !== 200 || response.body.length > maxBytes || !this.current()) return;
    const result = parseObject(response.body);
    if (!result.grant || Object.keys(result).length !== 1) return;
    const grant = object(result.grant);
    const original = sodium.base64_variants.ORIGINAL;
    // The enrolled host verifies the issuer signature with its pinned public key.
    const claims = parseObject(sodium.to_string(sodium.from_base64(text(grant.payload), original)));
    const now = Math.floor(Date.now() / 1000);
    const managementId = text(claims.management_id);
    if (Object.keys(grant).length !== 2 || Object.keys(claims).length !== 7 ||
      sodium.from_base64(text(grant.signature), original).length !== sodium.crypto_sign_BYTES ||
      sodium.from_base64(text(claims.nonce), variant).length !== 32 ||
      claims.authority !== issuer || claims.source !== 'managed' || !uuid.test(managementId) ||
      !uuid.test(text(claims.user_guid)) || !Number.isSafeInteger(claims.expires_at) ||
      Number(claims.expires_at) <= now - grantToleranceSeconds ||
      Number(claims.expires_at) > now + grantToleranceSeconds + grantLifetimeSeconds ||
      claims.attempt_hash !== sodium.to_hex(sha256(sodium.from_base64(proof.attempt.payload, original)))) return;
    const request = sodium.from_string(JSON.stringify({ proof, account_grant: grant, handle: null }));
    if (request.length <= maxBytes) return { request, managementId };
  }

  confirmed(bytes: Uint8Array, managementId: string): boolean {
    if (!bytes.length || bytes.length > maxBytes) return false;
    try {
      const result = parseObject(sodium.to_string(bytes));
      return result.destination === 'account' && result.management_id === managementId &&
        result.handle == null && result.receipt == null && result.error == null &&
        Object.keys(result).every((key) => ['destination', 'management_id', 'handle', 'receipt', 'error'].includes(key));
    } catch {
      return false;
    }
  }
}
