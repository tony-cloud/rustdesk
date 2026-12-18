# TcDesk 1.5.5 and server 1.1.16-tony.2 release checkpoint

GitHub published [TcDesk 1.5.5](https://github.com/tony-cloud/rustdesk/releases/tag/v1.5.5) and [server 1.1.16-tony.2](https://github.com/tony-cloud/rustdesk-server/releases/tag/v1.1.16-tony.2) as the latest public releases on December 18, 2026 at 13:00 UTC. This checkpoint covers publication and isolated testing. Production deployment is tracked separately.

The [client build](https://github.com/tony-cloud/rustdesk/actions/runs/50265452603) used `05641b5335c8cc0723429d6224e31685a6945085`. Twenty-seven jobs succeeded. The upstream RISC-V job, draft stage and native QUIC check were skipped. Apple accepted the app, DMG and CLI for both Mac architectures. The iOS package is unsigned.

All 25 client promotion tests passed. The [promotion workflow](https://github.com/tony-cloud/rustdesk/actions/runs/50299522935) validated all 22 build archives from four attempts. The 35 public client assets include `SHA256SUMS` and 34 payloads. Every checksum matched GitHub’s asset metadata, and all five locally tested packages listed below matched the published checksums.

## Windows and Linux source tests

The temporary verification branch at `5fd3072b7` added `.github/workflows/managed-access-os-check.yml` and `.github/scripts/managed_access_loopback.rs` over `1b676bd34`. Neither file shipped in 1.5.5. Each run built the unmodified `rustdesk-cli`, checked `--help` and ran the same six tests on each platform.

| Rust | Ubuntu 24.04 | Windows Server 2022 |
| --- | --- | --- |
| [1.90](https://github.com/tony-cloud/rustdesk/actions/runs/50235308418) | 6/6 passed | 6/6 passed |
| [1.75](https://github.com/tony-cloud/rustdesk/actions/runs/50237660952) | 6/6 passed | 6/6 passed |

- `only_the_approved_host_can_use_the_signed_lease_before_expiry`
- `enrollment_needs_an_existing_host_id_and_usable_public_key`
- `closing_a_mapping_interrupts_a_blocked_upload`
- `concurrent_http_uploads_and_downloads_reuse_the_tunnel`
- `cli_login_requests_only_a_terminal_for_the_session_user`
- `signed_lease_authenticates_terminal_cli_on_loopback`

The loopback test used a synthetic signed lease and challenge with a real CLI and host shell. It verified PTY resize, compressed output, the command result, exit code 27 and session cleanup. The HTTP tests covered concurrent transfers through a reused tunnel and cancellation of a blocked upload. Neither runner enrolled an installed host.

## Isolated macOS arm64 lab

The local lab used the Rocket HTTPS API for signed approval, password reveal, rotation and renewal. A synthetic peer registered with the API, and the login dispatcher verified the managed password. The lab checked expiry and confirmed rejection of a mismatched host key, an incorrect user, a replayed request and a reveal request after disablement.
The CLI opened terminal ID 0, resized the PTY, received zstd-compressed output and returned exit code 27. Each of 32 concurrent HTTP clients completed two 64 KiB round trips over the encrypted tunnel.

## Published client packages

| Tested package | SHA-256 |
| --- | --- |
| Intel Mac DMG | `84cb5b32e9518a8f293bc1fc76f00ee65e5ebb2ae3f13f3d2b670ed311e7511a` |
| Apple silicon DMG | `a715a430507a0689f875f31b8947bcae6b0f1ccc4268d3c864eb3b9b6e5a32d3` |
| Apple silicon CLI ZIP | `23c8582f46bb9a4a0c2d55c92bf8ae1ce535a384766a9798bec7ee961195c532` |
| Linux arm64 Debian package | `7d9286b45ecbbf406082d0b648d0c3863a2f975b4e6870632e684186afdfc6fb` |
| Linux arm64 CLI tarball | `76b4dde74531d53c0c284f62e63448c53be20772dc0927ec4c55729c6f44c3be` |

On both Mac architectures, signature and stapling checks passed for the app and DMG, and Gatekeeper accepted both. Both standalone CLIs passed `codesign --check-notarization`. The app-only `spctl` assessment classified each CLI as a non-app.

The app reported version 1.5.5 and the CLI displayed `--help` under Rosetta and natively on Apple silicon. The Apple silicon smoke test blocked network access and writes to the home directory. No macOS GUI sessions were tested.

An isolated Ubuntu 24.04.5 arm64 VM running X11 used the installed Debian package and matching CLI. The installed TcDesk host accepted a fresh local password and rejected a wrong password. The CLI resized the PTY from 25 rows by 91 columns to 39 by 123, received 32 KiB of output, returned exit code 27 and restored the local terminal settings.

The GUI client ran `--port-forward`. At both synchronization points, 32 simultaneous client sockets and 32 destination sockets shared one transport. All 64 HTTP POSTs and their replies matched the expected 64 KiB payload in each direction.

In the same Ubuntu X11 VM, the released arm64 `hbbs` binary matched its manifest (SHA-256 `0fff73a73d67248aba3405c165d2eb9611dbe01f4dd2a283a0d340741118ccb3`). The installed host enrolled through a local HTTPS proxy with certificate and hostname verification. Authenticated password reveal returned HTTP 404 before local opt-in and HTTP 200 afterward. The revealed password opened a fresh CLI session that passed the full terminal test.

Revoking enrollment immediately disabled reveal. After policy sync, a fresh login with the revoked password failed with exit code 1. The independent local password still passed the full terminal test. Terminal and port-forwarding sessions used unencrypted loopback inside the VM. These checks excluded production routing, relays, tenant delegation and two-factor authentication.

## Server package verification

Server revision `b3fb069` produced 41 public assets, including the signed Linux amd64 update ZIP with SHA-256 `11efd30c8823007d6fd459ee00d2ca7b086de5d8d6a763e2d7f305823a804eec`. Workflow records cover [candidate CI](https://github.com/tony-cloud/rustdesk-server/actions/runs/50235184762), [packaging](https://github.com/tony-cloud/rustdesk-server/actions/runs/50235379340), [main CI](https://github.com/tony-cloud/rustdesk-server/actions/runs/50238177340) and [promotion](https://github.com/tony-cloud/rustdesk-server/actions/runs/50241876451).

Offline verification with `server-sign` and OpenSSL checked all six signed update packages against the trust key in `trust.rs`. All 18 binaries matched the corresponding build outputs byte for byte. Windows archive paths used backslashes, so verification required `--bin-dir`.

## Regression surface

Client changes from `d0271f420` to `05641b533` modified nine files.

- `libs/base/src/managed_policy.rs` uses `map_or` for Rust 1.75 compatibility. An absent restart nonce remains valid. A supplied nonce must contain 1 to 128 bytes.
- `src/server/connection/windowed_read.rs` qualifies the error macro so the pending read-header path compiles with the same error message.
- `build.rs` links zlib for the arm64 GNU/Linux release CLI with `hwcodec` to resolve FFmpeg symbols.
- `.github/workflows/flutter-build.yml` retains the Linux Rust library for CLI linking. It builds x86_64 and arm64 CLI packages for Windows (EXE), Linux (tar.gz with `libraries.txt`) and macOS (ZIP). It confines RISC-V publishing to upstream.
- `.github/workflows/flutter-tag.yml` requires all six CLI assets and enables macOS signing. The build workflow signs and notarizes the app, DMG and CLI, then staples the app and DMG and verifies the results before upload. Nightly builds remain unsigned.
- `.github/scripts/sign-macos-app.sh` reads XML entitlements to verify audio input. `docs/client-release.md` describes signing and CLI use.
- Under `.github/scripts/`, `promote_client_release.py` and `test_promote_client_release.py` require 34 release files and successful macOS notarization before upload. A listed upstream RISC-V job must have been skipped without a runner or steps.

Server changes from `b8cd5a0` to `b3fb069` touched eight files.

- `crates/api-server/src/lib.rs` changes the advertised client version from 1.5.3 to 1.5.5 and tests the response. `crates/api-server/src/server_update.rs` has formatting changes only.
- `.github/workflows/release.yml` gates signing setup and checks all six update bundles, manifests and signatures.
- `Cargo.toml`, `Cargo.lock` and `crates/api-server/Cargo.toml` carry the server version bump. `README.md` and `docs/releases.md` document the release.
