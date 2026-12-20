# TCP and UDP forwarding checkpoint

In `ce4f87a82..1239b14d4`, each desktop tunneling window or CLI `forward`
command opens one authenticated, encrypted `PORT_FORWARD` session. TCP
streams and UDP datagrams share it. Remote desktop and file transfers
keep separate sessions. See the [CLI examples](cli.md#forward-tcp-and-udp-ports)
and [headless host grants](../tcdesk-host/README.md#allow-tcp-and-udp-services).

## Compatibility and limits

- Use updated peers for UDP. TCP remains the default service protocol.
  TCP and UDP can use the same local port. Each needs separate authorization.
  Reopen the desktop window to change transport or authorize new destinations.
- Either service can travel over TCP or KCP. Auto allows relay fallback.
  If UDP punching is unset, Auto respects the server-specific default and
  explicit `udp` opts in for this session even on a private server. Explicit
  or managed restrictions still apply. Forced UDP requires direct KCP and
  fails if punching fails. Signaling still uses TCP. The KCP wire format
  is unchanged. Forwarding uses no QUIC.
- At this checkpoint, headless hosts required `--direct-udp` for direct
  connections. New hosts now allow them by default, exposing the host IP
  to peers. Use `--relay-only` at initialization to opt out. Forwarding grants
  are limited to loopback. A headless tunnel allows 32 active channels. Each UDP source
  uses one channel per mapping. UDP channels expire after 60 idle seconds.
  Payloads can range from 0 to 65,507 bytes.

## Regression surface

Paths below are relative to the directory named in each group.

- **Shared protocol (`libs/base/`)**. `protos/message.proto` carries the
  service protocol and datagrams. `src/lib.rs` exports shared target checks
  and limits. `src/config/keys.rs` names the saved transport preference.
- **Native controller (`src/`)**. `client.rs` and `client/forward_transport.rs`
  enforce transport preferences and restrictions during connection setup.
  In `client/terminal_cli/`, `commands.rs`, `forward.rs`
  and `session.rs` parse rules, bind the matching sockets and request the
  targets at login. `ui_session_interface.rs` validates signed local ports
  and destinations when adding, restoring or launching rules.
  `port_forward.rs` filters invalid rules and negotiates one secure login
  for mixed mappings. `port_forward_mux.rs` routes replies to each local source.
- **Desktop host (`src/server/`)**. `connection.rs` selects legacy or
  multi-target forwarding at login. `port_forward_mux.rs` routes each
  channel to the authorized service using its requested protocol.
- **Desktop UI (`flutter/lib/`)**. `desktop/pages/port_forward_page.dart`
  separates service protocol from session transport. `desktop/pages/port_forward_rule.dart`
  validates all hosts when any rule uses UDP. `desktop/pages/server_page.dart`
  shows the protocol for incoming targets. `common.dart` provides the
  TCP/UDP label for `common/widgets/peer_card.dart`, `common/widgets/toolbar.dart`,
  `desktop/pages/connection_page.dart` and `desktop/pages/desktop_setting_page.dart`.
  The legacy settings label in `src/ui/index.tis` also names both protocols.
- **Headless host (`tcdesk-host/`)**. `src/settings.rs` stores separate
  grants and direct connection consent. `src/session.rs` and `src/forward.rs`
  check service permissions and route approved targets. `src/main.rs` and
  `src/transport.rs` load the shared KCP driver and handle direct connections.
  `Cargo.toml` and `Cargo.lock` pin its dependency. The repository workflow
  `.github/workflows/tcdesk-host.yml` tracks driver changes and installs
  build prerequisites.
- **Rendezvous server (`rustdesk-server`, `73b9379..a27cb1f6c`)**.
  `src/rendezvous_server.rs` replies to classic UDP `TestNatRequest` probes
  with only the observed source port so peers can start punching.
  `tests/hbbs_e2e.rs` verifies that response.
- **Tests and guides**. `flutter/test/shortcut_model_test.dart` checks
  the updated label and disambiguates bridge imports.
  `flutter/test/port_forward_test.dart` covers mixed rules and host checks.
  `flutter/web/js/src/connection.test.ts` adds `port_forward_udp: false`
  to the typed terminal fixture. `docs/cli.md` and `tcdesk-host/README.md`
  explain transport selection and protocol grants.

## Verification

On macOS arm64, 16 standalone host tests passed locally. Flutter 3.44.9
for arm64 passed five focused tests. In an earlier, broader Flutter run,
two unrelated quality and cursor tests failed because their fakes lack
methods. Both failures
reproduced on the baseline after disambiguating the bridge import.
Analysis reported baseline warnings and no errors.

The [native CLI checks](https://github.com/tony-cloud/rustdesk/actions/runs/50524003722)
used x86_64 debug builds at `30aa329ca`. Ubuntu 24.04 passed 87 focused
tests and one base test. Windows Server 2022 and Intel macOS 15 each
passed 74 tests. All three platforms passed two loopback PTY checks each.
The [web build](https://github.com/tony-cloud/rustdesk/actions/runs/50524843794)
at `1239b14d4` passed all 108 tests and produced the archive.

The [Ubuntu host builds](https://github.com/tony-cloud/rustdesk/actions/runs/50522227930)
at `30aa329ca` passed 20 minimal and 35 KVM tests on each of amd64 and
arm64. The encrypted KVM viewer test using vivid was ignored.
The [server port probe](https://github.com/tony-cloud/rustdesk-server/actions/runs/50524206798)
failed on the previous server and passed with the fix, alongside eight
signaling checks. All six [server CI jobs](https://github.com/tony-cloud/rustdesk-server/actions/runs/50524175167)
passed at `a27cb1f6c`, including the probe regression on Ubuntu amd64
and arm64.

The [isolated Ubuntu live run](https://github.com/tony-cloud/rustdesk/actions/runs/50524876780)
used a fresh profile, debug CLI `30aa329ca`, headless host `09ee5a466`
(binary identical to `30aa329ca`) and real hbbs and hbbr `a27cb1f6c`.

- Direct KCP used one connected UDP socket per peer process and no relay.
  Forced UDP failed without fallback when direct access was unavailable.
- TCP forwarding used one relay pairing. A separate file listing opened
  a second pairing. The original TCP socket and UDP mappings still worked
  afterward.
- Both transports carried concurrent TCP and UDP on the same local port.
  Two UDP sources reached two targets each. Replies arrived in reverse
  order at the right sources, including payloads of 0, 60,000 and 65,507
  bytes. The host rejected UDP for a TCP-only grant.

The live run did not cover a WAN, launch the GUI or use production services.
