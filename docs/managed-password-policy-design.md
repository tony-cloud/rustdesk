# Managed password policy and remembered connections

**Design proposal only.** No runtime changes or deployment are included. The v2 durations and limits below are proposed defaults.

The server controls managed password eligibility and rotation. New clients remember connections by default using revocable tokens. Even in legacy mode, they never save host passwords or reusable password equivalents locally or in personal or shared address books.

## Resolve managed password policy

Use the current verified host record. Resolve the tenant from `peer.team_guid` and the policy group from `policy_device.group_id`, independently of `grp`. Require active, approved enrollment. Deny managed access on revocation, conflicting assignments or an identity mismatch. An unassigned group inherits.

Each scope can **Inherit**, **Allow** or **Deny**. Either deny wins. After activation, require at least one explicit allow. Only allow accepts an optional rotation interval, from 1 hour through 30 days. Use the shortest specified interval, defaulting to 24 hours.

| Tenant | Policy group | Effective result |
| --- | --- | --- |
| Inherit | Inherit | Disabled, no explicit allow |
| Inherit | Allow, 8 hours | Enabled, 8 hours from group |
| Allow, unspecified | Inherit | Enabled, 24-hour default |
| Allow, 12 hours | Allow, 2 days | Enabled, 12 hours from tenant |
| Allow, 12 hours | Deny | Disabled by group |
| Deny | Allow, 8 hours | Disabled by tenant |

Eligible hosts apply signed policy automatically, without a standard-user switch. An OS administrator can block managed logins and renewals until locally cleared. Preserve click-only rules, MFA, approval and personal password settings.

### Administrator workflow

1. Restrict policy writes, activation and manual rotation to system administrators in the API. Preview affected hosts, changed deadlines and revocations before confirmation.
2. Show enrollment, effective decision and source, interval, next rotation, delivery status, last contact and any reported local disable. Store timestamps in UTC and display them using user preferences, defaulting to browser settings.
3. Restrict **Reveal password** to an interactive system administrator or an authorized interactive tenant administrator with matching `approved_team`. Recheck role, scope, eligibility, lease and acknowledgment at reveal time. Exclude passwords from lists, exports and notifications.
4. **Rotate password** preserves remembered access and live sessions. **Rotate and revoke access** invalidates managed tokens and denies renewal of existing managed sessions.

### Rotate independently of synchronization

Generate an independent high-entropy password per host and password epoch. Encrypt it at rest and seal delivery to the enrolled host. Never persist plaintext. Track issuance, deadline and acknowledged epoch separately from enrollment, lease and policy revision. Lease renewal and retries never reset the clock. Shorter intervals bring the deadline forward from issuance, possibly making rotation due immediately. Longer intervals start next epoch.

At expiry, reject the old epoch even if the host is offline. Serialize manual and scheduled changes against the current revision and epoch. Atomically replace the password and advance the epoch once per rotation. Increment the delivery revision on each change. Sign the host identity, revision, epoch, access generation, deadline, lease validity and sealed payload. Retries deliver the same committed result.

The host verifies and persists the update before acknowledging it. Reject stale or conflicting revisions and acknowledge identical retries. Replace the old password without overlap. Require the current acknowledgment for reveal and password login. A signed disable prevents delayed enables from restoring access. Never rotate a personal password.

On disable, incident revocation, reassignment or identity change, advance the managed access generation atomically with the change. Reject earlier managed tokens and renewals. Require fresh approval where the binding changed and issue a new password before resuming managed access. Ordinary rotation leaves this generation unchanged.

## What the controller remembers

Check **Remember this connection** by default for eligible interactive managed or permanent password logins. Show one destination, **Your account** or **This device only**. Unchecking it creates no token. If the destination changes, show the change before saving. Never issue a persistent token from a temporary password, cached credentials, a trusted-device MFA shortcut, click-only approval or another token login.

| Situation | Destination |
| --- | --- |
| Signed in, server confirms eligible address entry and authority | Private account token held by the server |
| Signed out or host unlisted, server-authorized host | Client token on this device, authenticated metadata available to the server |
| Truly standalone host | Client token on this device, local verifier on the host |
| Older host without token support | Manual password for this connection only |

**Client token.** The host issues a device-bound token and keeps its verifier. GUI and CLI share the handle and private key within one OS profile. Require OS secure storage for local remembering. Server-authorized hosts send only authenticated management metadata to the server and require both local proof and server authorization on use. Standalone hosts verify locally without sync. Signing in or adding a host to an address book never converts a client token into an account token.

**Account token.** Verify interactive login and a current personal or accessible shared entry server-side. Encrypt the token privately under the user's GUID, authority, host identity and scope. Keep it out of address books, exports and sync payloads. Sharing an entry never shares access. Losing qualifying membership revokes the account token. Restoring membership cannot revive it.

On any device, the account API requires a live login session to fetch or apply a cloud account token. Check account permissions, address membership, host identity and token validity for each connection. Bind transient device proof to that connection. Return only a one-use decision. The operator need not reenter the host password, and the device receives no persistent client token. Switching accounts isolates the previous user's access.

Expire tokens 30 days after issuance or 7 days after last successful use, whichever comes first. **Forget** names the selected destination and requests revocation of that token only. Remove the local handle for a client token. Report pending remote revocation if offline.

CLI `--remember` requests token issuance after eligible authentication. `--saved` uses tokens only. On denial, expiry or outage explain what failed. Never silently switch token types or retry cached credentials. Offer fresh authentication where allowed. Noninteractive commands return an error when interaction is required.

## Admission and issuance

The host checks password proof and local controls. Managed logins and server-authorized token connections require a fresh online decision, including on reconnect. Offline policy stays valid but cannot replace that decision.

### Saving an account token on first login

```text
Controller             Host                          Server
    |-- negotiate ----->|                               |
    |<-- challenge -----|                               |
    |-- login proof --->|-- validate eligibility ------>|
    |<-- required MFA and local approval                |
    |                   |-- request final decision ---->|
    |                   |<-- signed one-use decision ---|
    |<-- connected -----|-- successful login receipt -->|
    |-- remember request and transient key proof ----->|
    |<-- confirmation, account token stays on server --|
```

Bind the verified controller identity, key, requested destination, mode, scope and authenticated account when present to the attempt before login. Verify credentials and eligibility before MFA or approval prompts. A configurable `my_id` or hardware identifier alone cannot authenticate a device. Require key proof on a fresh challenge.

After required checks, revalidate authority, enrollment, applicable policy, lease, generation and credential status. Bind the decision to host identity, challenge, connection, mode, scope, generations and applicable password epoch or token. The host verifies all bindings and consumes the challenge once. Expire the decision within 30 seconds, capped by applicable lease, password deadline or token expiry. An issued decision can admit a connection within that window unless the host learns of the change.

For issuance require a short-lived, one-use host-signed receipt binding the successful password login, enrollment, controller, operator if present, key, destination, mode, scope and generations. Recheck key possession, eligibility, retention permissions and revocations. Standalone hosts perform equivalent checks locally. Remembering never waives MFA or approval.

Preserve the password source (managed or personal permanent) in the receipt, both token types, decisions, sessions and inventory. Managed policy revocation and incident rotation invalidate only managed access across both token types. Changing or removing a personal password invalidates its own tokens. Host clearing covers both sources and both token types.

## Three independent administrator actions

| Action | Affected records | What stays unchanged |
| --- | --- | --- |
| Revoke client token | One client token or all client tokens for a verified client ID across hosts in scope | Account tokens, including use on that device, and login sessions |
| Revoke account token | One account token or all account tokens for a user GUID across hosts in scope | All client tokens, even those associated with that user, and login sessions |
| Sign out everywhere | Only the target user's login tokens across devices | Both remembered token types, host token validation, account status, passwords, API keys and remote connections |

### Inspect and revoke tokens

Restrict cross-account token inventory and batch revocation in the API to interactive system administrators. Tenant password reveal permission grants neither capability. Account owners can forget only their own tokens.

Combine signed host reports with server inventory. Show separate management IDs, token type, password source, host, applicable client ID and user GUID, scope, creation, last use, expiry, status and last sync. Mark stale reports. Never expose usable identifiers, handles, proofs, verifiers, keys or passwords in inventory, ordinary sync, logs or audit.

Resolve client IDs to server-verified registrations. Preview aliases, multiple matches, counts and affected hosts. Recheck permissions and targets at execution. Atomically invalidate only the selected token type and scope, including pending receipts predating revocation. Make retries idempotent and reject stale inventory updates. Replacing a revoked token requires fresh eligible host password authentication for that destination. Revocation never bans a device.

### User manager > Sign out everywhere

> Sign out {user} on all devices? This invalidates only their login tokens. The account will stay active. Remembered host tokens and API keys will stay unchanged. Open remote connections will continue.

Add an administrator action in `../rustdesk-server/web/console/src/components/UsersCard.vue` and a targeted `POST /api/users/{target_guid}/sign-out-everywhere` in `crates/api-server/src/lib.rs` (proposed route). Require an interactive administrator with `users:write`. Validate the GUID, load the target and enforce user-management permissions server-side. System administrators can manage users across tenants. Tenant administrators can act only on users they may manage within their own tenant. Reject missing, invalid or out-of-scope targets.

Use the existing `delete_user_sessions(&target_guid)` path in the server's `crates/api-state/src/{tenant.rs,state.rs,database.rs}`. Never substitute the caller's self-logout or update account status. Repeating the action with no remaining sessions succeeds. Deleting the target user's login session rows invalidates only their login tokens. When the account API receives one of those tokens, return HTTP 401. Clear the app login session and prompt for sign-in.

Host token validation is independent of account login. Sign-out sends no host notification, triggers no host reset and changes neither remembered tokens nor validation decisions. In-flight and new requests with otherwise valid host credentials proceed as usual.

Audit actor, target, scope, result, affected count and UTC time for sign-out and revocation, as well as policy edits, reveals, rotation and issuance.

### Established remote sessions

Renew server-authorized remote sessions every minute with a five-minute limit from last authorization. Recheck eligibility, applicable access generation and, for token sessions, the specific token, scope and host reset generation. Account-token renewals check current account status, permissions and qualifying membership. Renewal does not require a live login session.

Ordinary managed rotation and pending password acknowledgment do not affect token use or renewal. Server revocation denies affected new decisions and renewals immediately. Hosts end affected sessions on denial or by the deadline even offline. Brief transport recovery may resume the same authorized session without extending its deadline. Standalone hosts have no remote revocation guarantee.

### One control on the host

Provide only **Clear all remembered connections** for token management. Ask for confirmation with this warning.

> This will disconnect everyone using a remembered connection and clear remembered access to this host on all devices and accounts. Users will need to enter the host password again. Passwords and connections started with a password will stay unchanged.

Persist a host reset generation separate from password epoch and managed access generation. Invalidate earlier tokens, pending receipts and token decisions. End token sessions immediately, even offline. Preserve password sessions and server policy. Reconcile the authenticated reset idempotently before accepting server-authorized tokens again. The server invalidates both token types for this host. Stale uploads cannot undo the reset.

## Compatibility and rollout

Inventory both directions against supported older releases before implementation. Negotiate capabilities before sending new fields to strict v1 parsers. For old controllers, preserve password proof while new hosts check managed authorization online and issue no token. New controllers accept manual passwords on old hosts without saving them. Preserve independently allowed methods.

Pin the upgraded managed policy contract per host independently of token records. Blocked or upgraded hosts never fall back to v1 managed policy. Older agents may retain a v1 lease for up to seven days. Stop legacy issuance and account for outstanding leases by upgrade or expiry before claiming enforcement.

Legacy settings approval alone never activates v2. A system administrator previews assignments and explicitly activates each reviewed scope. Issue a fresh password once per eligible host without an extra end-user step. Never auto-convert saved verifiers or erase ambiguous personal entries. Roll back by disabling managed access while preserving the version pin.

Integrate policy and delivery near server `crates/api-state/src/policy/protocol/password.rs` and host `src/managed_policy/delivery/device_password.rs`. Review admission in `src/transport_v1/host.rs` and `src/server/connection.rs`, controller authentication in `src/client.rs` and persistence in `src/client/desktop_peer_commit.rs` and `src/client/terminal_cli`. Use [RFC 9700 section 4.10](https://www.rfc-editor.org/rfc/rfc9700.html#section-4.10) and [RFC 9449 section 11.1](https://www.rfc-editor.org/rfc/rfc9449.html#section-11.1) as OAuth design references for sender binding and replay protection.

## Acceptance before release

- Verify policy precedence, reveal restrictions, emergency disable, duplicate delivery, expiry and rotation without deadline drift or token loss.
- Exercise both mixed-version directions, default remembering, opt-out, CLI errors, MFA and ineligible credentials. Inspect storage, inventory, sync and logs for secrets.
- Test two accounts and two controllers sharing an entry. Confirm cross-device access only for the entitled operator and no revival after removal and re-addition.
- Revoke a client token and then batch by verified client ID. Confirm account access on that device and login sessions survive. Repeat for account tokens by GUID and verify associated client tokens still work. Race issuance and stale sync against revocation.
- Sign out an active user on two devices. Verify both old login tokens receive HTTP 401 from the account API and a fresh login succeeds. Confirm both remembered token types and API keys stay unchanged, hosts receive no notification or reset, valid in-flight and new host requests succeed, and open connections renew without interruption. Test repeat sign-out and deny cross-tenant requests from tenant administrators.
- Clear all while offline, restart and reconnect. Confirm token sessions end, old receipts fail and password sessions and policy survive.
