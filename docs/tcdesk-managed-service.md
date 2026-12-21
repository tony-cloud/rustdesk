# TcDesk deployment

TcDesk installs alongside RustDesk. TcDesk uses the `org.tonycloud.tcdesk` bundle or app ID, the `tcdesk://` link scheme, and the `TcDesk` Windows service or `tcdesk.service` Linux systemd unit. Its default direct-IP connection port is TCP 22118. LAN discovery uses UDP 22119. Configure external rendezvous and relay servers with their existing addresses and ports.

TcDesk starts with its own device ID, security settings, and profile. An administrator migrating a device should configure its intended server in TcDesk and enroll it again. Record the new device ID and set up its unattended-access credentials in TcDesk. On macOS, sign the new bundle under your organization's Apple team and grant its own Screen Recording, Accessibility, and Input Monitoring permissions where required. Use your organization's provisioning for `org.tonycloud.tcdesk` on iOS. TcDesk uses the existing signed Windows printer and virtual display drivers, which are shared by applications on the host. Removing TcDesk leaves those drivers available.

## Set managed service policy

Install the desktop app and verify its unattended service before enabling machine policy. Restart the app and its service after changing the policy.

| Platform | Policy |
| --- | --- |
| Windows | Set the 64-bit machine registry value `HKLM\Software\Policies\TonyCloud\TcDesk\ManagedService` to the DWORD `1`. |
| macOS | Deploy a device configuration profile that forces Boolean `ManagedService` to `true` in domain `org.tonycloud.tcdesk`. Install the app at `/Applications/TcDesk.app`. |
| Linux | Create `/etc/tcdesk/managed-service` containing `1` followed by a newline. The directory and file must be owned by root and writable only by root. Use the system package installed at `/usr/share/tcdesk/tcdesk` or `/usr/bin/tcdesk`. |

Settings shows **Managed service** and the current service status. Users can close the window and disconnect sessions. Administrators use the operating system's service controls for maintenance. Desktop portable copies, AppImage and Flatpak, and mobile clients use their usual local controls. Use mobile device management for restrictions on enrolled phones and tablets.

## Stop or remove the managed service

- On Windows, an elevated PowerShell can run `Stop-Service TcDesk`. Use `Set-Service TcDesk -StartupType Disabled` to keep it disabled across reboots. Use Windows Installed Apps to remove TcDesk.
- On Linux, run `sudo systemctl disable --now tcdesk.service` for a persistent stop. The package manager can remove the TcDesk package.
- On macOS, an administrator can remove the two launchd jobs with `sudo /Applications/TcDesk.app/Contents/MacOS/TcDesk --uninstall-service`. For a temporary stop, boot out `system/org.tonycloud.TcDesk_service` and `gui/<uid>/org.tonycloud.TcDesk_server` for each logged-in user. The macOS screen session uses a user-domain LaunchAgent, which the user can still control within their login session. The machine policy governs the installed app's service settings.

The unattended-access password is a remote session credential. Service maintenance uses operating system administrator authorization.

## Enroll in managed settings

Machine enrollment and the **Managed service** switch are independent. Background delivery requires the installed service. On macOS, authorize service installation through the operating system. Run the commands below from an administrator terminal using `tcdesk` on Linux, `TcDesk.exe` on Windows, or `/Applications/TcDesk.app/Contents/MacOS/TcDesk` on macOS.

### When managed settings take effect

Once enrolled, the service checks for signed updates every 30 seconds. After failures it waits up to ten minutes between retries. An OS administrator can run `TcDesk --policy sync` for an immediate check. Running desktop processes check the local record every five seconds and apply supported changes automatically. Policy defaults respect saved user choices. Enforced settings override those choices while the policy applies. Permission changes take effect on the next connection. Settings marked `next-app-start`, such as hardware codec settings, require a restart.

### Managed settings while offline

After enrollment, TcDesk saves the last verified settings on the machine. The installed app and service verify and apply them at startup, even when the authority is unreachable. Managed settings have no offline time limit. The seven-day offline limit applies to the managed device password.

A new verified snapshot replaces the saved settings. The device clears its saved settings when it receives a signed revocation from the server. To clear managed settings while offline, run `TcDesk --policy unenroll` as an OS administrator. After unenrollment or revocation, restart both the app and the service to release settings that apply only at startup.

### Approve automatic enrollment

On first startup, the installed service in a [managed desktop build](client-release.md#host-access-and-release-settings) requests enrollment from its built-in HTTPS authority. Automatic enrollment requires no commands, URL entry or ticket. Manually configured servers remain visible in **Settings > Network**. Changing the API server there cannot redirect the request. Outgoing-only builds (`conn-type=outgoing`) and builds with registration disabled (`register-device=N`) skip automatic enrollment.

For a [fleet password](#authorize-a-fleet-password-before-enrollment), set the machine policy before the service first starts. Otherwise, leave it unset. Let the service start before running `TcDesk --policy identity`. Running that command first creates a legacy identity that requires manual enrollment.

1. Verify that the host is registered and enabled. For automatic verification, use a server that supports host verification and keep TcDesk running in the signed-in user's desktop session. If either is unavailable, the service retries without switching to an unverified request.
2. Check the current **ID** in **Settings > About** on that desktop or obtain it through a trusted channel.
3. As a system administrator, open **Device assignment and enrollment** in the console. Choose the device, then select its **TcDesk ID** once under **Automatic enrollment**. A verified request offers only the verified ID.
4. Select **Approve enrollment** and review the confirmation. If it mentions a separate password, confirm only if system administrators should have that access. For a legacy request, check both fingerprint excerpts as described below. You do not need to type or paste any ID or fingerprint.

TcDesk signs a fresh server challenge with both the active desktop host key and the machine policy key. The server checks the registered ID, both keys and the tenant assignment rules before allowing ID-only approval.

After migration, legacy RustDesk and current TcDesk IDs can share a machine UUID (shown as **GUID** in the console). The server counts one managed device per GUID and allows only one active enrollment. Search by ID, hostname or GUID is available only when multiple IDs share a GUID.

All registrations must be enabled. If all are unassigned, the device policy must also be unassigned. If any IDs belong to a team, only IDs on that team are eligible, even when legacy IDs remain unassigned. Automatic enrollment is blocked if the IDs span multiple teams or the device policy specifies a different team.

**Legacy requests.** A request without host proof, including one from a legacy 1.5.9 build, cannot prove which ID sent it. Even for a single registration, compare the selected ID and both read-only fingerprint excerpts in the confirmation with the same desktop through a trusted channel. Check **Fingerprint** in **Settings > About** and **Device policy key fingerprint (SHA-256)** in **Settings > General > Managed settings**. Cancel if any value differs or cannot be checked. Legacy approval cannot request a fleet password.

After approval, the service verifies and applies the signed settings automatically. Check the applied revision and last successful sync in **Managed settings**. Existing enrollments continue without another approval. Approval alone grants no tenant access.

**Managed settings** shows enrollment status and the device fingerprint. It omits the built-in authority URL and unenrollment instructions. From an administrator terminal, run `TcDesk --policy status` to inspect the authority, applied revision, last successful sync and setting sources.

Running `TcDesk --policy unenroll` clears managed settings locally and stops automatic enrollment across restarts. On the server, a pending request or approval remains until it expires or an administrator cancels it. An administrator must revoke an active enrollment separately in the console.

### Move or restore one device

Keep the original VM powered off and prevent it from restarting. Preserve the host profile and machine state together. Record the ID, GUID, fingerprints and applied revision before the move. A move that preserves the identity needs only the usual service startup and sync. Neither image command belongs in a migration that must keep the ID.

Keep the installed service and the intended desktop session running for recovery. The service can request recovery automatically when its policy key changes or the authority reports an enrollment or instance conflict. It proves possession of the host and policy keys against a fresh challenge. With a matching registered host and trusted enrollment binding, the server can restore the enrollment or rotate a lost policy key without another approval. A replacement enrollment invalidates the old password grants. Check access separately after recovery.

If automatic recovery has not started, an OS administrator can run `TcDesk --policy recover` to queue a request, including after local unenrollment if the server still has an active enrollment. Check **Managed settings** for progress and the next successful sync. `TcDesk --policy status` also shows the request ID once the server returns it. A queued request confirms only that the service has work to do. Ordinary enrollment and sync need no recovery command.

* **Pending** can mean a recent service restart. Allow 90 seconds from the previous service's last check-in and another poll. If it persists, have a system administrator inspect **Enrollment recovery**. Pending requests expire after 24 hours.
* **Conflict** means the server saw evidence of overlapping instances. The conflict survives the lease and request timeouts. Isolate the copy and check both VMs' power states in the hypervisor. Full clones can have identical fingerprints. Use the copy button beside **Recovery request ID** in **Managed settings** on the requesting VM and compare it with the ID under **Enrollment recovery** in the console. No typing is required. Keep the requesting service running if it is the intended replacement.
* **Rejected** leaves the original enrollment in place. **Register as new device** requires [local preparation of the isolated copy](#prepare-an-image-or-register-a-copy). Neither decision erases a machine remotely.

Recovery requires the embedded authority, an active enrollment for the same GUID and platform, and an eligible, enabled registration. A changed or unverified host may require administrator review. Repair network, desktop session or storage errors first. A corrupt record, invalid signature, changed authority or signing key, revoked enrollment or unfinished manual enrollment cannot be repaired by repeatedly queuing recovery. Preserve the last verified settings and investigate the error before considering manual enrollment.

Treat a snapshot taken before a replacement as a separate, potentially stale copy. Keep it offline. Restoring a disk does not reverse a server decision, and the server can refuse retired identities. An offline copy can still retain settings and usable credentials. Never start it alongside the current host to test which ID wins.

### Prepare an image or register a copy

**Both commands erase local identity and settings across profiles.** Use only an isolated image builder or a disposable copy. First make a protected, restorable backup of the stopped machine, including all profiles, machine policy state and file or registry permissions. Keep the backup outside the image and offline. Do not run either command on the original device you intend to keep.

Use the installed desktop build without a preset remote password. Use standard local profiles only.

| System | Profile coverage |
| --- | --- |
| Windows | `AppData\Roaming\TcDesk\config` under the default and registered ProfileList profiles on fixed local drives, `%SystemRoot%\ServiceProfiles\LocalService` and `%SystemRoot%\System32\config\systemprofile`. Start the service as SYSTEM. |
| Linux | `.config/tcdesk` under `/root`, homes in `/home`, `/etc/skel` and eligible local homes from `/etc/passwd`. Start the service as root. |
| macOS | `Library/Preferences/org.tonycloud.TcDesk` under `/private/var/root` and homes in `/Users`. Start the service as root. |

Exclude redirected, roaming, custom and unmounted profiles from the image or rebuild from a clean base. The commands cannot guarantee cleanup outside the scanned paths. They remove the host ID and keys, saved passwords, local and default preferences, known peers, address book and group caches, machine policy key, enrollment attempts and cached managed settings. They retain selected server, transport, capture and service options in `TcDesk2.toml`. Review external machine policies, including fleet password authorization, separately. This procedure does not sanitize logs, backups or the rest of the OS.

1. Stop the service, prevent automatic restarts and close all TcDesk sessions, windows, tray processes and command-line helpers across accounts.
2. As an OS administrator, run just one command from the installed application. For a template, run `TcDesk --prepare-image`. After the capture-ready message, shut down immediately and capture the powered-off image. For a copy that should coexist with the original, run `TcDesk --register-as-new` on that copy only. Both perform the same local reset. Neither changes the original server assignment.
3. If preparation fails, do not capture or distribute the image. Some files may already be gone. Correct the reported issue, such as an unsafe link, access failure or invalid configuration. If startup reports interrupted preparation, repeat `--prepare-image` while stopped or restore the complete backup in isolation.
4. On each new machine, start the installed service before opening the app. It creates a fresh instance UUID, random host ID and host key pair. A failed initialization must be corrected before use. Never capture a template after this first start.
5. Verify each host has a distinct ID, GUID and fingerprint. Confirm registration and [approve its new enrollment](#approve-automatic-enrollment) separately. Check the applied revision and last sync, then configure any required unattended access for that host.

### Enroll manually with a ticket

The ticket procedure remains available for existing device identities and builds without a built-in authority.

1. Run `TcDesk --policy identity`. The first run creates a dedicated device policy signing key. Give the displayed device GUID, public key and SHA-256 fingerprint to the policy administrator through a trusted channel. The administrator checks the fingerprint before issuing a device enrollment ticket.
2. Run `TcDesk --policy enroll https://policy.example.org` with your actual HTTPS authority. Verify the printed authority and device fingerprint and enter the ticket at the hidden terminal prompt. Enrollment completes when the device verifies and stores its first signed snapshot.
3. Check the applied revision and last successful sync in **Settings > General > Managed settings**. Run `TcDesk --policy status` to inspect the authority and setting sources.
4. To leave the authority offline or cancel pending enrollment, run `TcDesk --policy unenroll` as an OS administrator. Local preferences become effective again. A policy authority change or signing-key rotation requires a new ticket and local enrollment. Revocation by the authority releases managed settings once the signed revocation reaches the device.

The desktop settings page shows the saved preference in the current profile. The policy server receives the stored snapshot revision and the source of each observed managed setting. The device reports any accepted settings that its desktop build cannot apply. A service can report an enforced value or a permission ceiling directly. On macOS and Linux it can also ask the authenticated active desktop process whether a user choice overrides a policy default. A missing desktop report leaves that source unknown. The acknowledgment contains source labels only.

The `enable-audio` permission controls capture of the host's audio for the remote session. Incoming voice calls use the host's existing call prompt and playback controls.

For explicit device key rotation, clear enrollment, remove the private key as an OS administrator, run `--policy identity` again and approve the new fingerprint. Keep this key in administrator-controlled storage. A missing or corrupted identity requires local recovery. The private Unix file is `policy-identity.key` beside `managed-policy.json` under `/etc/tcdesk` on Linux or `/private/var/db/tcdesk` on macOS. Windows uses the 64-bit machine registry under `HKLM\Software`, with `SigningKey` in `TonyCloud.TcDesk.PolicyIdentity` and the public `State` in `TonyCloud.TcDesk.ManagedPolicy`. For a storage-permission repair, restore the OS-admin protection of these locations before running the command.

### Authorize a fleet password before enrollment

Automatic password setup is off by default. To enable it, the device administrator must set the machine policy **before the first automatic enrollment attempt**. Use the exact HTTPS origin embedded in the build, for example `https://policy.example.org`, with no trailing slash, path, query or fragment. The **Managed service** switch does not authorize a password.

| Platform | Machine policy |
| --- | --- |
| Windows | In the 64-bit registry view, set `HKLM\Software\Policies\TonyCloud\TcDesk\ManagedDevicePasswordAuthority` to the origin as `REG_SZ`. Use the installed client. |
| macOS | Force the string `ManagedDevicePasswordAuthority` in the `org.tonycloud.tcdesk` domain with a device configuration profile. Install at `/Applications/TcDesk.app`. |
| Linux | Put only the origin and an optional final newline in `/etc/tcdesk/managed-device-password-authority`. Use a regular file. The file and all parent directories must be root-owned, with no symlinks or group or other write access. Run `/usr/share/tcdesk/tcdesk` or `/usr/bin/tcdesk`. |

The console discloses the password request before approval. After verified enrollment the service requests a separate password for that host. Only system administrators can view it. Signed settings still apply if password delivery needs to retry. **Settings > General > Managed settings** shows whether setup is pending, active, expired or disabled. Adding the policy to an existing enrollment, a pending settings-only request or a ticket enrollment cannot enable this access.

If the device administrator removes the machine policy after approval but before the service redeems it, the service cannot use that approval for settings alone. Cancel the approval or wait for it to expire, then approve the new request. If the server already enrolled the device but the reply was lost, revoke that enrollment before approving a replacement.

For an enrolled device, remove the machine policy to stop fleet password logins while keeping managed settings. At the next sync the service clears pending or active fleet access locally even if the authority is offline. For immediate removal after enrollment, run `TcDesk --policy disable-device-password`. Restoring the policy does not re-enable a cleared password for that enrollment.

### Enable a password for one managed host

For an explicit per-host grant after enrollment, start the installed host in the intended desktop session and verify its device ID. On macOS and Linux the service needs an active user session to read the host ID and public key. From an OS administrator terminal, run one of these commands.

- `TcDesk --policy enable-device-password` grants system administrators access to this host's managed password.
- `TcDesk --policy enable-device-password <tenant-guid>` also grants access to administrators of the specified tenant. Use the tenant's lowercase, hyphenated UUID.

Each enable command replaces any fleet grant with a new manual grant. Removing the fleet policy does not withdraw a manual grant.

### Password lifetime and removal

When permanent passwords are enabled, the host accepts either a fleet or a manually granted password alongside the local password. Click-only approval still requires a click. If two-factor authentication is configured, each login with the managed password requires a fresh code, even on a trusted device.

The machine record contains a signed password encrypted to the host's existing key. Protect the desktop account and its TcDesk configuration. Anyone with the host private key and the record can recover this host's password. The service renews the credential during policy sync. The host can use its last verified credential offline for up to seven days. Server changes take effect after sync or when the credential expires. A different host ID or key cannot use the saved credential. Enable it again after changing the host identity or re-enrolling.

Run `TcDesk --policy disable-device-password` to remove the credential locally, even when offline. The command then asks the authority to remove it. If the request fails, the authority can retain the password until it expires. Revoke the enrollment in the admin console if you also need to end machine management. Before downgrading to a client without fleet support, disable any pending or active password. If automatic enrollment is still pending, use `TcDesk --policy unenroll` and cancel the request in the console. Older clients can reject records containing unfamiliar fields.

### Windows ARM64 enrollment prompt

The prompt restores the console mode after a read error. Pressing Ctrl+C may terminate TcDesk before it restores the mode. If typing stops appearing in your terminal, open a new terminal window.
