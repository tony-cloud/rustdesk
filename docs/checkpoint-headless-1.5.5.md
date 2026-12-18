# Headless Linux host checkpoint

The standalone Linux host accepted terminal, TCP forwarding and file transfer sessions over an encrypted relay from the [published v1.5.5 desktop and CLI](checkpoint-release-1.5.5.md). The lab used the new host with password authentication and local v1.1.16-tony.2 servers. The published controllers predate the change that lets multiple forwarding rules share a tunnel.

## Isolated Ubuntu ARM64 results

The host ran as a non-root user without a login session, display or session bus in an Ubuntu 24.04.5 ARM64 QEMU guest. The X11 controller and test servers ran outside the host cgroup. The guest had no external route or DNS.

* The CLI rejected an incorrect password. With the correct password it opened a shell as the host user, resized the PTY after 23 seconds idle, received 32 KiB of matching output, returned exit code 27 and restored the local terminal settings.
* While the shell was open, 32 concurrent TCP connections each completed two 64 KiB HTTP uploads. All 64 responses matched the expected bytes. On the first attempt the shell timed out before opening, so only the HTTP checks passed. The rerun waited for the shell prompt and passed both checks with the same running host. The cause of the timeout is unknown.
* The desktop client uploaded 1 MiB to the allowed directory and downloaded a separate 2 MiB file. Byte comparisons and SHA-256 matched in both directions.

The **128 MiB limit** applied to the host and its children in a **3 GiB VM**. This run did not test a machine with 128 MiB of physical RAM. Idle host RSS was 6,120 KiB and peak RSS was 8,468 KiB. The cgroup peaked at 5,849,088 bytes with swap disabled and no OOM events. RSS includes shared mappings that Linux may charge to a different cgroup.

## Packaging and CI

All 12 host tests passed as root and again as a non-root user in isolated ARM64 Ubuntu. Installing the `.deb` enabled the unconfigured service but left it inactive. The configured service ran as root under systemd. A separate direct run used UID 1000. Upgrade and removal both preserved the configuration file. Removal stopped the service. Purge cleared service enablement.

[Linux host CI](https://github.com/tony-cloud/rustdesk/actions/runs/50347118993) passed on amd64 and arm64 and produced SHA-256 checksums for the archives and Debian packages. [Web CI](https://github.com/tony-cloud/rustdesk/actions/runs/50347118801) passed. The offline web suite passed all 108 tests.

The [Linux controller tests](https://github.com/tony-cloud/rustdesk/actions/runs/50348122508) covered `b43dccdef` using temporary workflow commit `892934b0c` on Ubuntu 24.04 with Rust 1.75. All 31 tests passed with `cargo test --locked -p rustdesk --lib port_forward -- --test-threads=1`. Two listeners shared an already negotiated encrypted stream in the test.

The [Linux live relay test](https://github.com/tony-cloud/rustdesk/actions/runs/50355006756/job/155341932079) verified tunnel sharing from the first encrypted login. A temporary test compiled the controller code at `b43dccdef` with Rust 1.75 on Ubuntu 24.04 and ran it against verified `tcdesk-host` and v1.1.16-tony.2 `hbbs` and `hbbr` binaries. Both approved loopback destinations replied concurrently. The relay recorded one pairing, and `ss` showed one established relay connection each for the controller and host. Removing the first rule closed its listener and socket. The second destination still replied over the same relay sockets. The test ran in an isolated network namespace with a local relay and exercised neither the UI nor production routing.

## Regression surface

Commit `352aa8a91` keeps the Linux host and Debian service in [tcdesk-host](../tcdesk-host/README.md) with a separate build in `.github/workflows/tcdesk-host.yml`. The host accepts up to two encrypted relay sessions. Terminal access, forwarding to allowed destinations and transfers under a chosen directory are opt-in. The shell runs with the service user's privileges, which default to root in the package.

* `libs/base/protos/message.proto` adds a login request flag and a peer capability so both ends can agree to carry multiple destinations over one tunnel.
* `src/server/connection.rs` ignores the new request field on the existing desktop host. `flutter/web/js/src/connection.test.ts` updates a fixture for the wire format. Web runtime behavior is unchanged.

Commit `b43dccdef` changes the native controller's TCP forwarding path.

* `src/ui_session_interface.rs` scopes tunnel sharing to one forwarding window. `src/client.rs` sends the requested mode at login.
* `src/port_forward.rs` requires an encrypted TCP connection and peer support for both multiplexing and multiple destinations before sharing across rules. Older peers keep their existing forwarding paths. RDP and KCP are excluded.
* `src/port_forward_mux.rs` associates channels with their listener so closing one rule leaves other rules connected.

## Production scope

The production Linux amd64 server self-updated to `v1.1.16-tony.2` and remained stable at 139 seconds, beyond the watchdog window. Rollback remained available. The server advertised the public client `v1.5.5`.

The production HTTPS enrollment challenge returned HTTP 200. A synthetic desktop host enrolled with consent. The controller had no signed-in account, so the production server rejected the connection before password authentication.

An administrator used the protected reveal action to retrieve the managed password. That password authenticated sessions against an isolated endpoint. The CLI resized the PTY, received 32 KiB of output and returned exit code 27. The desktop tunnel completed two HTTP round trips with 4 KiB of random data each. These sessions used isolated routing. Managed login through the production server remains unverified.

Cleanup disabled the synthetic guest's managed credential. The guest synchronized the change, removed its lease and completed local unenrollment. The console accepted the revocation, but the guest could no longer acknowledge it because it was offline and its one-time identity had been removed. The test created no account and left the login policy unchanged.
