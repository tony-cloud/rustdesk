# Windows driver packages

Run the backend in the privileged broker. Use architecture-matched x64 or ARM64 binaries. The Rust build neither installs drivers nor starts services.

## Export

Build a dedicated distribution of [usbipd-win v5.3.0](https://github.com/dorssel/usbipd-win/tree/aa3db8b82c4cb5071fd31bc54211606c70886912). Apply `usbipd-win-5.3.0.patch` from this directory with `git apply` in a clean checkout of `aa3db8b82c4cb5071fd31bc54211606c70886912`.

Install [.NET SDK 10.0.405](https://dotnet.microsoft.com/en-us/download/dotnet/10.0) and the [Native AOT prerequisites](https://learn.microsoft.com/en-us/dotnet/core/deploying/native-aot/#prerequisites) for both Windows targets. The patch pins Native AOT 10.0.16 to address [GHSA-p3jp-9v83-76w9](https://github.com/advisories/GHSA-p3jp-9v83-76w9). Keep NuGet auditing and locked restore enabled when building releases.

From the upstream checkout, build the service and run the focused tests for the host architecture. Replace `arm64` with `x64` on x64 Windows.

```powershell
dotnet tool restore
dotnet restore UnitTests --locked-mode --configfile nuget.config
dotnet build UnitTests -c Release --no-restore -p:Platform=arm64
dotnet UnitTests\bin\arm64\Release\net10.0\UnitTests.dll --filter 'FullyQualifiedName~ClaimDevice_InterruptedDuringRetry|FullyQualifiedName~LoopbackDisconnectReleasesOnlyItsOwnLease|FullyQualifiedName~ReadMessageAsync_Parts|FullyQualifiedName~ReadNonIsoUrb_UnsuccessfulIoctl'
```

All five focused tests and the Native AOT build passed on each [GitHub-hosted Windows runner](https://github.com/tony-cloud/rustdesk/actions/runs/53084709004) (x64 and Windows 11 ARM64) with patch SHA-256 `197a9542c1e6b6339df57cd4e444c2ba8256d3f85a669c4a473d05f118c6b022`. The run covered functional tests over loopback and builds. It used no USB drivers or physical devices and signed no packages.

The claim test uses an unreachable bus and port on a real loopback connection. It requires the pending retry to exit within one second of either broker EOF or service cancellation.

A failed or cancelled non-isochronous IOCTL can leave the original request length and a success status in the buffer. The service returns `-EIO` (−5) with zero bytes in either case. The lease test uses two loopback connections and a temporary registry key under the current user. It checks that each connection receives a distinct lease and that disconnecting removes only that connection's key. It needs no drivers.

Follow the [release workflow](https://github.com/dorssel/usbipd-win/blob/v5.3.0/.github/workflows/build-installer.yml) for the architecture-specific publish and MSI steps. Sign the package and retain the signed VBoxUSB and VBoxUSBMon drivers. Distribute the modified service with its GPL-3.0-only license and corresponding source.

Use a dedicated installation with no pre-existing device bindings. The modified service occupies the upstream `usbipd` service slot and changes access for other USB/IP clients, including WSL. It binds only to 127.0.0.1 on TCP 3240 and omits the installer's subnet firewall exception. Do not deploy the standard installer as a fallback.

Each connection begins with a new 36-byte ASCII GUID from the service. Restrict write access to `HKLM\SOFTWARE\usbipd-win\Devices` to SYSTEM and administrators. The broker checks the listener, policy, instance, hub path and descriptors before creating the matching volatile key. The service accepts only that GUID and bus ID. This disables automatic binding and prevents a second local connection from taking over a lease. Both sides remove the key at teardown. On simultaneous service and broker failure stale volatile keys expire at reboot. Their GUIDs cannot authorize a new connection.

Some hub drivers expose only the active configuration. Capture requires complete configuration, HID and network evidence.

The [RK3506 export probe](../../../../../docs/usb-tunnel-architecture.md#reproduce-windows-physical-export) predates claim cancellation. It ran on Windows 11 ARM64 with a locally built unsigned test MSI and signed drivers under normal enforcement. The x64 MSI checks used an earlier patch and covered packaging only. Sign release packages before deployment.

## Import

Use [usbip-win2 v.0.9.8.1](https://github.com/vadimgrn/usbip-win2/tree/v.0.9.8.1) with the signed UDE driver and `%ProgramFiles%\USBip\usbip.exe`. Restrict write access to the installation directory. Upstream supports x64 on Windows 10 1903 or later and ARM64 on Windows 11. Windows 10 ARM64 import requires a separately qualified driver.

The backend issues one low-latency attach against an ephemeral 127.0.0.1 listener with a fresh local bus ID. If the CLI loses its attach receipt, rollback requires one exact match for that address, port and bus ID in the UDE list. If recovery fails, inspect the list and confirm device identity before manual recovery.

The importer pump completes pending requests on link loss. The Windows broker also tracks each request until the UDE socket write succeeds, so IPC loss triggers a local drain before detach. A partial write that stalls leaves the stream unusable. The broker stops writing and attempts a bounded detach on that port. Test this path on the signed driver before release.

## Release checks

Check TCP listeners, registry ACLs, driver signatures and loopback rejection on both architectures. Confirm that another local connection cannot access a captured device. Test unplug and re-enumeration, denied policy, interrupted setup, lost heartbeat with outstanding transfers and process termination. Measure time to native driver recovery and verify the temporary key and UDE port disappear. A Rust build cannot establish these runtime properties.
