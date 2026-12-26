# Managed access and appearance in TcDesk

This guide describes the source tree. Check each installation’s version and delivery status before relying on a policy. The [design proposal](managed-password-policy-design.md) records the original requirements.

## Activate managed passwords

1. Sign in to the console as a system administrator. Under **Managed settings** open **Devices and groups**. Verify enrollment, approval, tenant and policy group for each intended host. Approving enrollment alone does not activate the new password rules.
2. Open **Managed passwords**. Select the tenant or policy group. Choose **Inherit** to make no decision, **Allow** to grant access or **Deny** to block it. Among active scopes, either denial wins and at least one scope must allow. The shortest specified interval wins. Allow accepts 1 hour to 30 days, with a 24-hour default if neither scope specifies an interval.
3. Select **Activate this scope** and **Preview changes**. Check the affected hosts, effective source, changed deadlines and revocations before applying. Saving an inactive scope leaves other active scopes in effect. To block access even when another scope allows it, activate a denial.
4. Check last contact, delivery and the next rotation for each host. On the installed host use `--policy status` and `--policy sync` to inspect and refresh delivery. An OS administrator can block managed access with `--policy disable-device-password` and clear the block with `--policy enable-device-password`. Local approval and MFA requirements still apply.
5. Use **Show password** to retrieve the last version the host confirmed. Only an interactive system administrator or an authorized administrator of the approved tenant can reveal it. The console masks it by default. Use **Copy** without displaying it, or **Show** and **Hide** to control visibility. The password stays on the clipboard until you overwrite it. Keep it out of tickets and logs.

### Rotation and offline access

**Rotation due** is the scheduled replacement date. Shortening the interval can make rotation due immediately. Lengthening it takes effect on the next password. **Rotate password** requests a replacement and preserves remembered access and open sessions. The host switches passwords when it applies the signed update. During **Rotation pending**, **Show password** still returns the last confirmed version. If the host applied the replacement but its acknowledgment was lost, the previous password will fail. When available, **Show unconfirmed password** displays the candidate separately. The host may still be using the previous version. Refresh after sync.

An upgraded v2 host can check its installed password locally even after the rotation date and online lease expiry. An authorized administrator can still retrieve the last confirmed version from the server while the host is offline and the policy permits access. To connect without the server, use [encrypted LAN access](cli.md#connect-over-an-encrypted-lan) and enter the password manually. Local approval and MFA still apply.

**Rotate and revoke access** also revokes managed tokens, prevents existing online managed sessions from renewing and hides the previous password in the console. Neither rotation action changes personal passwords. A disconnected host can still accept the old password until it receives the change. For immediate protection on that host, run `tcdesk --policy disable-device-password` as an OS administrator. Use an active **Deny** to keep managed access disabled centrally.

Update the API and console together, then upgrade hosts and controllers. Older v2 hosts can still reject expired passwords. Activation stops legacy issuance for affected hosts. Existing v1 consent rules and lease limits still apply to legacy grants. Allow outstanding leases to expire before assuming enforcement across the fleet. Deactivation leaves upgraded hosts on v2. Use manual password entry with older peers where permitted.

## Connect with a signed-in account

Connect by ID while signed in to the host’s management server. Supported clients can request a one-time login grant for a host with enabled, confirmed managed access and a current online lease. No address-book entry or remembered token is required. The server checks the account at login and renewal.

- System administrators qualify across tenants. Tenant administrators qualify only for hosts in their own approved tenant.
- For a device owner, a system administrator must first check the identity and ownership of the listed same-tenant account in **Managed settings** > **Managed passwords**, then choose **Verify owner**. Assignment alone is insufficient. **Revoke owner access** withdraws this permission. Verification grants no right to reveal the password.

A grant covers one login attempt for at most 30 seconds. The host still enforces approval and MFA. If automatic access is unavailable, use the normal password or approval prompt. **Forget this connection** removes a remembered credential only. To stop automatic access, remove the account’s eligibility or disable managed access.

With the server, host and controller upgraded, each device clock can be up to 10 minutes ahead of or behind the server. Managed access checks allow another 30 seconds for transit. This allowance extends neither the grant nor the five-minute renewal grace period. Keep clocks synchronized for TLS certificate checks.

Desktop 1.5.12 can report a generic rejection if an online check fails after a local password match. Check server connectivity and clock settings before rotating the password.

## Remember or forget a connection

In the desktop password dialog, check the destination beside **Remember this connection**. Clear the checkbox before signing in for one-time use. An eligible managed or personal permanent password login can issue a token. Saving managed access requires online authorization even when the host accepts a password offline. Temporary passwords, approval alone and token reuse do not create new remembered credentials. Address books do not distribute the password or the token.

- **Your account** requires a signed-in user with a qualifying personal or shared address entry. Use the same account on another device. The server checks current access when you connect. Sharing the entry does not grant another user your token.
- **This device only** uses the controller’s OS profile. Signing in later does not transfer it to the account. The desktop app and CLI need access to the same secure store and matching connection scope. macOS uses Keychain, Windows uses Credential Manager and Linux requires `/usr/bin/secret-tool` and an accessible Secret Service. A locked store, a headless session without that service or an unsupported platform can prevent local remembering. Use a fresh password if saving fails.

Tokens expire after 30 days or 7 days without successful use, whichever comes first. In the session toolbar choose **Forget this connection** for the displayed account or device. If remote revocation is pending, reconnect to complete it. Standalone hosts verify device tokens locally and have no central revocation guarantee.

### CLI

Replace the placeholders with a plain peer ID and the reference printed to standard error during remembering. Keep that reference for the same profile and destination. Enter the password at the prompt.

```text
tcdesk-cli --profile lab --remember terminal <ID>
tcdesk-cli --profile lab --saved terminal <ID>
tcdesk-cli --profile lab forget <ID> device <REFERENCE>
tcdesk-cli --profile lab forget <ID> account <REFERENCE>
```

Choose one forget command for the saved destination. Omit `--profile lab` throughout to use the default profile. Without either flag, the CLI tries eligible signed-in access before prompting. Both flags skip automatic managed login. Put either flag before `terminal`, `files`, `forward`, `camera` or `kvm`. Tokens are scoped to the connection mode. IP addresses and IDs with server suffixes are ineligible. `--saved` stops if the token is unavailable or approval or MFA is required. Start a fresh interactive login in that case.

## Choose what to revoke

| Goal | Action | Effect |
| --- | --- | --- |
| Require a user to sign in again | In user management, choose **Sign out everywhere** for the target user. | Invalidates account sign-ins. Automatic managed sessions cannot renew. API keys, remembered tokens and independent password sessions survive. Sign in again to request account access. |
| Remove a controller’s remembered access | In **Managed settings** open **Remembered connections** and select **Client tokens**. Review one token or revoke by client ID. | Leaves account tokens and sign-ins intact. The controller can still authenticate with a password. |
| Remove a user’s remembered account access | Select **Account tokens**. Review one token or revoke by user GUID. | Leaves device tokens and sign-ins intact. |
| Clear every remembered connection to one host | On that host open desktop security settings and confirm **Clear all remembered connections**. | Disconnects token sessions even offline and invalidates both token types for this host. Passwords, password sessions and policy remain in place. The host reconciles with the server on reconnect. |

Sign-out requires an interactive administrator with user-management permission. Tenant administrators are limited to users they can manage in their tenant. The next account API call with an invalidated login returns HTTP 401. Repeating sign-out is safe.

Central token revocation requires a system administrator. Select one host or all intended hosts. Preview matching registrations, aliases, hosts and token counts before confirming. Refresh and preview again if the targets changed. Server-authorized sessions renew every minute and end on denial or at most five minutes after the last authorization if the server is unreachable. Automatic managed login and centrally authorized token use require an online decision. Manual v2 password sessions rely on the host’s installed policy.

## Set tenant branding and personal colors

In **Appearance**, a system administrator can select a tenant. A tenant administrator edits their own tenant. Under **Tenant branding**, set the console title and managed client title independently, choose a default accent and save the branding. Titles accept up to 64 characters without control or direction marks. Leaving one blank restores TcDesk. Managed clients receive branding through policy synchronization.

A personal accent takes precedence over the administrator’s tenant default, followed by icon blue `#007ACC`. This also applies to administrators. **My accent color** changes only the current console browser preference for that account, server and tenant. Desktop **Primary Color** uses a local preference scoped to the tenant when assigned. The web client loads its branding on sign-in and clears it on sign-out. Reset the personal color to follow the tenant again. Personal color changes leave titles and logos alone.

Choose a PNG, JPEG or WebP up to 8 MiB, at most 8192 pixels per side and 16 million pixels total. Drag or use arrow keys to position the logo, adjust zoom and confirm the 4:1 crop. The console exports a 1024 × 256 PNG. The API accepts a 4:1 PNG or JPEG up to 4096 × 1024 and 1 MiB, then stores a 512 × 128 PNG capped at 300 KiB. If the crop exceeds the limit, simplify the image. **Use Tonycloud logo** restores the bundled artwork when saved.

## Check the uploaded web client

Open **Settings** and inspect the web client panel after uploading. Compare the hosted version and content build ID with the intended artifact. The build writes the client Settings version and a 12-character content ID to `version.json`. The server compares the version string with stable `1.5.10`. A `1.5.11` test upload therefore shows a mismatch. Two builds with the same version can have different IDs. An unknown version gives no evidence of a match. Uploading a web build does not change the stable release advertised to native clients.

## Change surface

Paths are relative to the named repository. Braces group files that serve the same path through the application.

### Client

- `flutter/lib/{mobile/pages/home_page,models/user_model}.dart` update the web client header and refresh branding when the signed-in account changes.

- `libs/base/{protos/message.proto,src/managed_policy.rs}`, `src/managed_policy/{delivery,delivery/{bootstrap,device_password,recovery},mod,overlay,store}.rs` carry the negotiated login fields, apply signed password updates and retain tenant appearance. New delivery modules handle password v2 and branding.
- `src/{client,server/connection,server/connection/hardware_kvm,transport_v1/{authority,desktop_ingress,file_wire,host},trusted_devices/{client,config}}.rs` route authentication, authorization and renewal across supported transports. New `src/remembered/` modules own controller proof, host verification, revocation and OS storage.
- `src/client/{desktop_peer_commit,io_loop/desktop_loop,login_method,terminal_cli/{commands,credentials,session}}.rs` handle credential selection, prevent password persistence and expose CLI token operations. `src/{cli_admin,flutter,flutter_ffi,ipc,lib,ui_interface}.rs` connect host administration and UI actions to the native runtime.
- Under `flutter/lib/`, `common/widgets/{address_book,dialog,peer_card,toolbar}.dart`, `models/{ab_model,model}.dart` and `web/bridge.dart` cover address-book filtering, login, forget and bridge behavior. `main.dart`, `desktop/pages/{desktop_home_page,desktop_setting_page}.dart` and `desktop/widgets/tabbar_widget.dart` expose host reset, titles, logo and theme through the new desktop appearance helpers. `src/lang/*.rs` supplies UI labels.
- `flutter/web/js/{build_flutter,generate}.py` stamp web uploads. `.github/workflows/flutter-build.yml`, `Cargo.{toml,lock}`, `flutter/pubspec.yaml`, `libs/portable/Cargo.toml`, `tcdesk-host/Cargo.{toml,lock}`, `tools/native-quic-profile/Cargo.lock`, `appimage/AppImageBuilder-*.yml` and `res/{PKGBUILD,rpm*.spec}` cover build dependencies, packaging and version metadata. Existing test changes are in `flutter/test/{managed_session_ab,shortcut_model}_test.dart`.

### Server

- `crates/api-server/src/{lib,policy,webclient_host}.rs` and `crates/api-utils/src/types.rs` expose administration, sign-out, branding and installed build information. `crates/api-state/src/{database,lib,tenant,policy/{mod,protocol,protocol/{bootstrap,password},store}}.rs` persist scoped decisions, deliver policy and invalidate login sessions separately. New migrations and password, remembered-access and branding modules implement these operations. `Cargo.lock` and `crates/api-server/Cargo.toml` include image processing support.
- Under `web/console/src/`, `components/{DevicePasswordDialog,DevicesCard,UsersCard,policy/PolicyCard,settings/WebClientPanel}.vue` and `components/policy/policy.ts` expose delivery, user actions, policy tabs and version comparison. New password and token panels provide previews. `components/{BackupCard,DashboardCard,GithubButton}.vue`, `views/{IndexPage,LoginPage}.vue`, `index.css` and `i18n/locales/*/{core,admin,index,policy}.ts` integrate labels, branding and theme with the new appearance controls and store.
- `README.md`, `crates/api-server/src/policy/tests.rs`, `crates/api-state/src/policy/protocol/tests.rs` and `tests/hbbs_e2e.rs` cover documentation and test expectations. They do not change runtime behavior.

## Default logo provenance

The bundled Tonycloud logo was generated with built-in ImageGen in transparent-background mode. Copies are at `flutter/assets/tonycloud.png` and `../rustdesk-server/web/console/public/tonycloud.png`. The generation prompt was

> Create a modern simple horizontal logo for “Tonycloud” on a genuinely transparent background. A compact geometric cloud symbol incorporating a clear negative-space T sits to the left of the exact word “Tonycloud” in custom semi-bold geometric sans serif lettering. Use the solid blue #007ACC of the TcDesk app icon. Crisp flat vector-like edges, optically balanced spacing, legible at small size. One single landscape lockup, centered, proportions four times wider than tall, minimal padding. No tagline, mockup, gradient, shadow, frame or texture.

## Deployment and validation on December 22, 2026

Production ran server development revision `2c5c9c2`. CI run `50958754250` built the Linux amd64 binaries. The deployment ZIP was signed locally and verified before deployment. HTTPS was ready and the server stayed up past the watchdog window. The rollback revision was `0aa9e76`. The deployment left policies unchanged. The hosted web client was `1.5.5`, while the advertised stable release was `1.5.10`.

- All 81 server tests and 61 Flutter tests passed. Synthetic native and server checks verified password rotation and separate revocation. The migration check ran the old version, upgraded to the new version and returned to the old version.
- On Ubuntu, client `3d3070d78` completed password logins in both directions with official releases `1.2.3` and `1.5.5` in runs `50960180593` and `50963398969`. The checks used an Xvfb session ID.
- In `12c48b9ed`, the Ubuntu home page’s **Download** button saves the package directly. Run `50977595437` on Ubuntu 26.04.1 exercised the extracted callback with UI stand-ins. The full desktop UI remains unverified by that run.
- Chrome validation used a mock tenant and web candidate `1.5.11+80`, build `884413c80e9f`. This candidate was separate from the production upload.
- Runs `50959510732` and `50976824541` produced no Apple arm64 build. The native macOS installation stayed on `1.5.10`. No Intel build was installed.

### Ubuntu packages

Run `50977989866` built both packages from the same application source as `12c48b9ed`.

| Architecture | Package SHA-256 |
| --- | --- |
| amd64 | `c9ab16730894b3b55973165ec272fa7bcf2898b210290a7c774b13d65c44ce79` |
| arm64 | `fcc97d05a6929637d189499d83d2960e1fbb72a8ab3c54de4b167229a2bd3884` |

Smoke test `50985462248` resolved package dependencies on Ubuntu 26.04 amd64. The extracted binary reported `1.5.11`. With networking limited to loopback, its X11 window was still visible after five seconds under Xvfb. The test did not activate the service or click **Download** in the running app.
