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
