# Browser trusted devices

When a host accepts a permanent-password login and a verification code, the user can ask the host to remember this browser. The host decides whether it will issue a 32-byte bearer credential. On a later connection the same browser can present it alongside the password proof. Host password policy, approval, expiry, and revocation still apply. [Native client](../src/trusted_devices/client.rs) · [Host](../src/server/connection/trusted_devices.rs) · [Wire messages](../libs/base/protos/message.proto)

## Identity and consent

The browser opens credential storage only after verifying the rendezvous signature over the requested peer ID and static signing key, verifying the peer signature over the session key exchange, and installing the relay cipher. A versioned tuple binds the grant to the page origin, resolved rendezvous URL including its path, effective decoded rendezvous root key, verified peer ID and static key, and local account partition. The account partition is an explicit guest marker or the existing fingerprint of account authority and credential. Rotating the account credential requires a new opt-in. Signing back in with the identical credential and authority may reuse an earlier grant. The host receives neither the tuple nor the browser account identity. Ephemeral keys, relay location and wire session ID change between connections. [Peer verification](../flutter/web/js/src/peer_auth.ts) · [Account scope](../flutter/web/js/src/account_scope.ts)

The browser advertises V2 when protected storage works. Both hardware-ID fields stay empty. A password-bearing login may carry a saved token. A challenge must advertise `trusted_device_v2_supported` before the unchecked trust option appears. A legacy host offering only `enable_trusted_devices` gets a normal verification code. The browser accepts a checkbox submission only for its current session, socket and verification prompt. Password resubmission, a wrong code, cancellation and reconnect discard that consent.

Only an accepted login response containing peer information can issue a credential. The browser checks terminal and KVM requirements first and consumes the explicit request once. Errors, malformed tokens, unsolicited issuance and duplicate responses cannot create grants. If the host omits the requested token or the browser cannot store it, the session remains connected and tells the user the browser could not be remembered. A host rejection follows the host's ordinary authentication flow. At an accepted primary login's verification prompt the user can choose a fresh code-only connection. It gets a fresh wire session ID and disables V2, stored tokens, hardware IDs and persistence for its lifetime.

## Storage and deletion

A dedicated IndexedDB database holds wrapping-key metadata and encrypted grants. A non-extractable AES-GCM-256 CryptoKey is generated outside IndexedDB transactions. Competing tabs select one committed key under a read/write transaction. The browser reads back the structured clone and checks that it can encrypt and decrypt before enabling the feature. Each write has a fresh 96-bit IV and a 128-bit tag. Authenticated data is the canonical scope reconstructed from the verified connection. Browser storage denial, a blocked open or a cryptographic failure leaves verification-code authentication available.

The JS runtime keeps bearer bytes only while sending or saving. General preferences, localStorage, recent peers, address-book export, logs and Dart events never receive the token. A script running under the same origin can use the CryptoKey. This design protects exported settings and avoids a plaintext credential at rest.

General settings can forget every trusted-device credential for this origin and browser profile. One transaction clears the grants and retires the wrapping key generation. A pending write compares its captured generation before committing. The session also checks its socket, login round and account revision around asynchronous operations. Forgetting cannot recall an already sent request. Host-side revocation removes the grant at its issuer. Forgetting a remote password remains a separate action.

## Acceptance

- Use signed wire fixtures for opt-in, opt-out, a wrong code and a new unchecked prompt, legacy-only offers, repeated success, missing or malformed credentials and unsolicited issuance. Verify key rotation, account changes and stale socket completions.
- With two browser engines, exercise real key cloning, ciphertext persistence across reload, simultaneous initialization, storage denial and a write racing with Forget from another tab. Exercise the Flutter checkbox and settings confirmation. Check that the code and bearer never enter browser preferences.
- Pair two independent profiles with a native host. Use fresh wire session IDs to check recognition, isolation and revocation of just one profile. A host's recent-session TOTP cache can otherwise hide a failed trust check.
