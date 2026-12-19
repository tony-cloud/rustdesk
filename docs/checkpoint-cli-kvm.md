# TcDesk CLI and headless KVM checkpoint

This note covers client revisions `6277ed077..930c3074f` and the companion
relay fix in `rustdesk-server`. Published 1.5.5 binaries predate these changes.
See the [CLI guide](cli.md), [client packaging notes](client-release.md)
and [host installation guide](../tcdesk-host/README.md).

## Verification

- [Native CLI checks](https://github.com/tony-cloud/rustdesk/actions/runs/50513080761)
  passed at `930c3074f` with debug x86_64 builds. Ubuntu 24.04 passed 68 tests
  and Windows Server 2022 passed 55 with Rust 1.75. Intel macOS 15 passed 55
  with Rust 1.81. Each platform passed two synthetic loopback PTY command
  checks, isolated profile checks and rejection tests for missing `--saved`
  credentials and invalid `--remember` use. Two-way saved login checks used
  the desktop `PeerConfig` library without launching the GUI. Linux also
  passed a 1 MiB stack probe.
- The [Ubuntu 24.04 live run](https://github.com/tony-cloud/rustdesk/actions/runs/50514193204)
  used CLI `930c3074f` and hbbr `73b937970` (dev profile, `transport-v1`)
  over loopback. The run did not deploy the relay.
  After one `--remember` login, 50 consecutive `--saved` file listings took
  28 to 34 ms each with no delay between calls. Both PTY sessions returned
  exit code 27, file hashes matched, two forwarding rules shared one connection
  and FFmpeg decoded virtual KVM video. The CLI stopped before pairing when
  credentials were missing or a required console was unavailable. All 60
  sessions closed cleanly.
- The [Ubuntu relay test](https://github.com/tony-cloud/rustdesk-server/actions/runs/50513431045)
  `simultaneous_relay_requests_forward_data` failed at `b3fb069`. All six
  tests passed at `73b937970`.
- The [Ubuntu 24.04 host workflow](https://github.com/tony-cloud/rustdesk/actions/runs/50510044243)
  at `604f8c4cf` passed 14 minimal host tests and 29 KVM host tests on each
  architecture (x86_64 and arm64) and produced checksums for both packages.
  Neither binary links directly to GUI libraries. The KVM package's FFmpeg
  dependencies can pull in X11 libraries indirectly.
- An ARM64 VM without a display streamed encrypted VP9 from a V4L2 vivid
  source (YUYV, 640 × 360 at 30 fps). Permission checks passed. A simulated
  CH9329 serial port recorded key and mouse button releases on disconnect.

The physical NanoPi-M6 (RK3588),
hardware encoder, camera and CH9329 remain untested. KVM operation with
128 MiB of RAM is also unverified.

## Regression surface

The following existing paths changed to support the new commands and host.

- `src/bin/rustdesk-cli.rs` and `src/lib.rs` expose and dispatch the desktop
  CLI commands so profile selection precedes configuration and session startup.
- `src/client/terminal_cli.rs` shares login and interrupt handling across
  sessions. `src/client/terminal_cli/tty.rs` reads prompts from the controlling
  terminal so redirected input stays available for transfers. The new
  `src/client/terminal_cli/session.rs` boxes the session future before
  interrupt handling to limit Windows main thread stack usage.
- `src/common.rs` bypasses desktop IPC for named profile server and key
  lookups. `src/client.rs` requires protected rendezvous signaling before
  sending a CLI account token, including during relay setup.
- `src/port_forward_mux.rs` exposes tunnel closure so the CLI can stop
  listening when the shared connection ends.
- In `rustdesk-server`, `src/relay_server.rs` matches or queues a waiting
  peer in one critical section so simultaneous requests cannot miss each
  other. Network I/O runs outside the lock.
- In `src/server/hardware_kvm/`, `capture.rs` returns RGBA bytes and
  `mod.rs` wraps them for desktop capture. `input.rs` and `owner.rs` use
  host-specific mouse constants and permission checks. Desktop consent stays
  in `mod.rs` so the headless host can reuse device handling without GUI code.
- In `tcdesk-host/src/`, `main.rs` handles KVM help and shutdown,
  `session.rs` checks versioned KVM requests and camera permission, and
  `settings.rs` requires separate opt-ins for viewing and input. Even the
  minimal host rejects file roots that could overwrite the trusted KVM profile.
- `tcdesk-host/Cargo.toml` and `tcdesk-host/Cargo.lock` provide optional KVM
  dependencies. `tcdesk-host/packaging/build-deb.sh` distinguishes package
  filenames. `.github/workflows/tcdesk-host.yml` builds and checks both
  variants for direct GUI linkage and checks that the minimal host avoids FFmpeg.
- `docs/client-release.md` and the packaged `tcdesk-host/README.md` link to
  the command guide. The packaged README uses GitHub links because the
  host archive omits the repository's `docs/` directory.
