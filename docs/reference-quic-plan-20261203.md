# Referenced QUIC implementation proposal

Source: https://chatgpt.com/space/page_d193a8f46c608191a26990a2986a4dc2

Retrieved 2026-12-03. This is the referenced proposal, not verified current implementation. The user's additional requirement is silent UDP recovery without reconnect popups or UI-driven frame updates.

# Decision

Build an additive native QUIC transport for TcDesk, retain the existing TCP, KCP, WebRTC and WebSocket paths, and add explicit connection preferences. Use a stable relay for the first mobility release. Both native endpoints connect outward to that relay as QUIC clients, so either endpoint can change its local address while its QUIC connection remains alive.

Start with paced CUBIC. Evaluate BBR as a separate transport-library task after queueing and recovery work can be measured. Do not create another private reliable UDP protocol or make the existing no-congestion-window profiles more aggressive.

Provide optional packet obfuscation before the first UDP handshake, with protected signaling over verified WSS. The first obfuscation profile should implement a pinned, reviewed Salamander-compatible envelope around QUIC. Preserve TLS authentication and the existing peer authentication/encryption inside the relay.

The work has two distinct continuity contracts:

- **Connection migration:** the same QUIC connection and ordered stream survive an address change. No peer login or application reconnect occurs.

- **Session reattachment:** a new QUIC or TCP/WSS connection attaches to a retained authorized session after the original transport fails. This needs a new authenticated application protocol.

Complete both contracts for the full feature. The first can ship earlier with its limits stated explicitly. A physical outage still pauses remote control until a usable route exists.

# Baseline and scope

Prepared 3 December 2026 for implementation in these source snapshots:

| Component | Revision |
| --- | --- |
| Native client and controlled host | `tony-cloud/rustdesk@12086743338ebd683bd8f7b4b9670c85fa088c54` |
| Client shared library | `tony-cloud/hbb_common@c5fd3524562e9675759d9a9be8c10520c1596484` |
| Rendezvous and relay server | `tony-cloud/rustdesk-server@ed3a76b063a1abf66a439d12f861fef725de28e1` |
| Server shared library | `tony-cloud/hbb_common@dd6f4bd3bc1402b3912603fb95702bbe837af1f1` |
| Locked KCP implementation | `rustdesk-org/kcp-sys@938eda3e5e9757a612385503af7a6cb1189b2cdd` |
| Patched WebRTC implementation | `rustdesk-org/webrtc@49c89bd8d30e6e62e4c1a96cee38fdc11f79ef63` |
| QUIC candidate inspected | Quinn 0.11.12 and Quinn-proto 0.11.18, release commit `eaec0db4bcb698f76df736d89938743c88a2ad5f` |

“Viewer” means the controlling application. “Host” means the controlled application, whose Rust code calls it the server. “hbbs” is the rendezvous service; “hbbr” is the relay. Implement host-side incoming policy and central deployment policy, plus a per-connection preference in the viewer, so either meaning of server-side configuration is covered.

Initial QUIC scope is native remote desktop and ordinary file-transfer sessions. Audit terminal, camera, raw port forwarding, multiplexed tunnels and side switching before adding them to the supported set. The raw forwarding path can clear the usual stream encryption, so the encryption claim in this plan is scoped to modes that retain the peer-encrypted record stream.

Browser runtime work is separate. The current repository documents a hand-written TypeScript client outside its tracked tree. Native Rust changes will not implement browser behavior automatically. Keep its existing WebRTC/WSS paths working. [R1] [R2] [R3]

This is a source-based design. Performance numbers below are proposed acceptance targets; they are not measured results.

# Findings that drive the design

| Current behavior | Consequence for implementation |
| --- | --- |
| KCP turbo uses MTU 1200, 1024-segment send/receive windows, nodelay, 10 ms update, fast resend 2, and `nc=1`. The existing option can enable its congestion window. | Aggressive reliable UDP already exists. Window growth alone does not address mobility or overload. |
| The WebRTC fork also defaults to bypassing the SCTP congestion window. | Compare against the actual patched fork, not an assumed stock WebRTC baseline. |
| WebRTC carries application messages on one ordered, fully reliable data channel. | It retains ordering delays between messages; it is not an RTP video transport. |
| KCP uses a fixed connected UDP socket. WebRTC has no implemented ICE restart and ends its initial candidate-signaling lifecycle after setup. | Neither path supplies the requested general address-change recovery. |
| The viewer breaks its loop after eight seconds of KCP silence, or three seconds after WebRTC reports Disconnected, roughly eight seconds overall under normal scheduling. | This is earlier reconnect, not preservation of the live session. Inline sends can delay those checks. |
| Host EOF/errors run cleanup. Desktop sends have a 12-second timeout and the receive watchdog is 30 seconds. | A surviving QUIC connection is insufficient if application timers already destroy the host session. |
| `disable-udp` selects the host's registration transport. Separate switches control session punching and WebRTC. | Do not implement “prefer TCP” by aliasing `disable-udp`. |
| Unset UDP/IPv6 punching and WebRTC options default off against a private rendezvous authority. | The new preference must account for these defaults without changing untouched installations. |
| `RDP?` and `RDP!` are visible 12-byte UDP punch messages. Rendezvous protobuf and standard ICE/STUN have separate visible setup traffic. | Obfuscating only application payload leaves setup recognizable. |
| hbbr currently accepts TCP and WebSocket, pairs by UUID, and forwards one ordered stream. | A UDP relay listener and careful pairing/framing changes are required. |

Sources: client selection and recovery [R4] [R5]; options and probes [R6]; KCP [R7] [R8]; WebRTC [R9]; host lifecycle [R10]; relay [R11].

The host declares unbounded message channels, but video production also waits for frame-fetched feedback. Do not describe normal video as unlimited production. The concrete missing contract is an aggregate byte budget and maximum useful age across application, codec, transport and relay buffers. Existing video QoS already measures queue-inclusive delay and should remain in use. [R10] [R12]

# Alternatives and tradeoffs

| Option | Useful result | Remaining work | Decision |
| --- | --- | --- | --- |
| Tune existing KCP | Fastest compatible experiment; existing peers remain usable | Authenticated address migration, pacing, queue discipline, obfuscation and session preservation still need work | Keep as legacy fallback and benchmark |
| Extend WebRTC with ICE restart | Reuses current transport and can help browser/native recovery | Persistent authenticated signaling, candidate generations, DTLS/SCTP survival testing and current framing limits; custom obfuscation breaks standard browser interoperability | Keep, with a separate recovery project if browser mobility is prioritized |
| New QUIC transport | Maintained reliability, transport flow control, authenticated path validation, connection IDs and future independent streams | Integration, relay, policy, queues, application timers and optional obfuscation | Recommended |
| New custom UDP with aggressive retransmission | Full control of wire behavior | Reimplements congestion control, migration, security, replay protection, flow control and diagnostics | Reject for this feature |

QUIC and BBR are separate choices: QUIC is the transport, while BBR is one possible congestion controller. BBR controls sending rate and in-flight volume using a path model. It does not preserve a desktop session or conceal a handshake. The current IETF BBR draft describes BBRv3; the name of a library configuration does not establish that it implements that version. [S1] [S2] [S3]

On variable LTE capacity, fixed-rate loss compensation is a poor default. Hysteria documents that its Brutal controller increases offered load to compensate for loss and needs an accurately specified capacity. Borrowing its obfuscation format does not require adopting that controller. [S4]

# Connection preference and policy

Use three ordinary UI choices: `Auto`, `Prefer TCP`, and `Prefer UDP`. “Prefer” permits fallback. Keep hard allow/deny rules in a separate administrator policy.

Proposed contract:

| Setting | Scope and meaning |
| --- | --- |
| `transport-preference` | Viewer session/per-peer override: auto, prefer_tcp, prefer_udp |
| `incoming-transport-preference` | Host default, stored in service-visible `Config` and synchronized through IPC |
| Allowed transports | Intersection of deployment restrictions, host restrictions, viewer restrictions and available implementations |
| Route policy | Existing direct/relay/proxy requirements remain independent and authoritative |
| UDP obfuscation | Off or a configured profile; optional “required for UDP” constraint |
| Congestion algorithm | Native sender setting controlled by deployment policy; advanced diagnostics until validated |

Resolve hard restrictions first. Resolve a soft preference from an explicit session choice, then a saved per-peer choice, host suggestion, deployment default and Auto. A host that must enforce TCP uses the allowed-transport policy rather than relying on a soft preference. Report policy conflicts instead of silently ignoring them.

Auto with the feature disabled or unavailable runs the current selection path. With V2 enabled, Auto uses the existing preference for a viable direct route and includes the new negotiated candidates. Under explicit Prefer UDP, an allowed UDP relay may outrank direct TCP; explain this in the setting description. TCP preference must include TCP-based WSS. Diagnose the actual wire transport rather than inferring it from the `Stream::Tcp` enum, which already wraps KCP.

Keep the existing 2.5-second preference window as an initial configurable upper bound for holding a ready fallback while a preferred candidate is pending. Measure it on the user's links before changing defaults. A definitive preferred-candidate failure releases the fallback immediately. This selection window is independent of the network-recovery grace period.

A SOCKS/proxy requirement must never be bypassed by an ICE or QUIC socket. Relay-only remains relay-only. A profile requiring masked UDP must not silently try clear KCP, STUN, or unmasked QUIC; it may use an allowed verified WSS fallback.

Host settings must be read by the background service. The current WebRTC code deliberately avoids reading its UI-only LocalConfig setting in that process. Use the existing canonical key registry and IPC/configuration path. [R4] [R6] [R13]

# Negotiation and relay admission

Add versioned capability fields to the rendezvous protocol in both hbb_common branches. Allocate unused field numbers after checking both descriptors. Preserve existing tags, including the WebRTC ticket fields at 1001. Zero or absent means legacy behavior.

Keep these capabilities distinct:

- A native endpoint supports QUIC, application Session V2, or later media lanes.

- A relay supports a QUIC leg, a legacy TCP/WSS bridge, and selected obfuscation profiles.

- A host permits those modes for this session purpose.

A new viewer can use QUIC to a capable relay even when the host only supports TCP. Direct QUIC and Session V2 require capability on both peers. Never derive support solely from a version string.

Negotiate over the existing protected control route. For a deployment using obfuscation, require verified WSS for bootstrap; custom encrypted TCP does not conceal every control-plane fingerprint. Bootstrap must supply the endpoint/profile before the first UDP packet. Pin the server authority and authenticate the remote peer using the existing peer identity path.

A new QUIC relay admission ticket should bind an authorized pairing ID, caller role, attempt ID, target/session purpose, relay authority, expiry and nonce. Keep it separate from the existing relay key, peer password, obfuscation secret and future resume capability. Do not bind ongoing mobility to the original source IP. Enforce address policies separately after validation.

The initial transport race must stop before relay pairing and peer login:

1. Establish candidate sockets or QUIC handshakes.

2. Resolve preference and retain one candidate.

3. Cancel the other candidates.

4. Send one relay pairing request for that attempt.

5. Perform peer authentication and login once.

Current hbbr pairs the second connection with the first by UUID alone. Sending the same legacy RequestRelay UUID over competing TCP and QUIC viewer legs can pair the viewer with itself. New pairing with simultaneous attachments requires authenticated roles and attempt identifiers. Do not introduce that machinery accidentally while adding a preference toggle. [R11]

Missing capabilities permit an ordinary legacy attempt. An administrator's required capability or obfuscation rule must fail clearly when unsupported. Certificate failure, identity mismatch and authorization refusal must not trigger a weaker unauthenticated fallback.

# QUIC implementation checks before integration

Quinn is the first candidate because the application already uses Rust and Tokio. Three release-specific findings must be resolved in a small transport prototype.

## Toolchain

Quinn 0.11.12 and Quinn-proto 0.11.18 require Rust 1.85. The client declares 1.75, and release workflows pin 1.75 or 1.81 for several builds. Inspect actual build targets and the Sciter ABI constraints before choosing an upgrade. A passing stable CI job does not prove the release jobs can build the dependency.

Prefer a reviewed toolchain upgrade for supported modern native targets. Keep unsupported legacy targets on their existing transports if necessary. Verify that feature-disabled builds and the lockfile remain consumable by every retained toolchain; conditional compilation alone does not prove that. Do not select an old security-sensitive transport release just to avoid this decision. Pin the full resolved dependency and crypto-provider set. [R1] [R14] [S5]

## BBR and the packet scheduler

Quinn documents its BBR implementation as experimental. In the inspected release, BBR computes a pacing rate, but the send path passes the congestion window and RTT to a generic pacer, whose rate is approximately `1.25 * cwnd / RTT`. The packet scheduler does not consume BBR's calculated pacing rate through that interface.

Therefore, enabling `BbrConfig` does not establish the integrated BBR behavior this project wants. Use paced CUBIC for the first release. A later BBR task must verify delivery-rate sampling, application-limited handling, the actual packet scheduler, loss/ECN response, fairness and path-change reset. Evaluate an upstreamable correction or another maintained QUIC implementation if needed. Do not label this implementation BBRv3. [S6] [S7] [S8]

## Local path reset

Quinn's rebind event calls `local_address_changed()`, which changes the connection ID and sends a ping. In the inspected revision, that method does not reset local RTT, congestion, pacer and MTU state. A separate lower-level `path_changed(now)` method does, but the inspected high-level API does not expose an equivalent wrapper.

Prove that both sending directions relearn after a real route change. A narrow upstreamable API hook may be needed. A pure NAT port rebind can preserve useful estimates; Wi-Fi to slow LTE should not continue with the old capacity model. Do not assume rebind resets every subsystem. [S8] [S9]

# Relay architecture and legacy compatibility

The first new transport uses two terminated QUIC legs: viewer to stable hbbr, and host to stable hbbr. Both apps are QUIC clients. The relay forwards the original peer-encrypted ordered records between them. TLS on each leg authenticates the relay; peer identity and authorization remain separate.

This topology follows QUIC's client-migration model. A direct connection can be added later, normally putting the endpoint expected to move in the QUIC client role. Arbitrary movement of the QUIC server endpoint is not a general QUIC v1 guarantee. Endpoint rebind also affects all connections sharing that endpoint. Assign endpoint ownership deliberately. [S1] [S10]

Use one reliable bidirectional QUIC stream for each existing application byte-stream connection in the first release. A `QuicDuplex` adapter implementing the existing async I/O bounds can be wrapped by `FramedStream::from`, much as KCP is today. Preserve the existing encrypted record counters and ordering. Carry transport kind, current validated path, byte progress and recovery state in a small feature-specific handle so the UI and watchdogs do not mistake the adapter for physical TCP. [R7] [R15]

At hbbr:

- Read the initial framed pairing request.

- Preserve any bytes already read beyond that request.

- Switch byte-stream pairs into the appropriate raw forwarding mode.

- Retain frame-to-binary-message conversion when the other leg is WebSocket.

- Use independent bounded pumps for the two directions, with shared cancellation.

- Preserve admission limits, quotas, bandwidth accounting, address restrictions and audit behavior.

- Define EOF, reset, STOP_SENDING and close behavior; terminal failure must release both pumps.

The existing relay loop awaits sends and rate-limit tokens inline. Copying that loop unchanged into the new branch can let one blocked direction stall the other. Leave the proven legacy branch unchanged and give the new branch its required cancellation/backpressure behavior. [R11]

## Mixed relay mode

Support an upgraded viewer using QUIC to a new relay, paired with an unchanged native host using TCP. The host continues to see its original reliable peer stream. Viewer migration then need not cause a new host login.

The promise is limited to the period in which the same viewer QUIC connection, host TCP connection and application session remain alive. The shortest timer wins: desktop send can fail at 12 seconds in the inspected host, idle checks at 30 seconds, and other timers may fail sooner. Test released native builds instead of assuming their timers match this fork.

Do not drop encrypted video records at the relay, replay saved ciphertext on a new stream, fabricate application keepalives, or claim the legacy host can roam. Display both legs accurately, for example “Viewer QUIC relay, host TCP.” A relay restart or terminal QUIC failure still requires ordinary reconnect in this mode. [R10] [R11] [R15]

# Recovery behavior

Install native notifications for meaningful interface, route, address, suspend/resume and mobile network changes. Use the platform's supported callbacks, with a small coalescing/debounce layer. Keep monitoring and QUIC I/O independent of a blocked application send.

On a relevant event:

1. Re-evaluate the permitted route and address family.

2. Open or rebind the endpoint using the supported QUIC API.

3. Send validation/probe traffic immediately on the available route.

4. Preserve the live application connection, authorization, crypto counters and display subscriptions.

5. Relearn path capacity and invalidate the old application's queue-delay baseline through a feature-specific QoS hook.

6. Return to active operation when the path is validated and traffic progresses.

Do not accept a new source as authorized merely because it carries a known KCP conversation ID, session number or QUIC connection ID. Require transport authentication and path validation.

For silent blackholes without an OS event, use QUIC ACK/PTO progress and bounded liveness probes. Some failure detection is unavoidable when the OS has no new information. Do not add a fixed high-rate ping loop or reset recovery indefinitely on every network notification.

For new-to-new sessions, propose a 30-second maximum recovery grace as an initial product setting, measured from the first loss of usable progress. Begin recovery immediately; the grace is the lifetime limit for retained state. It does not delay recovery. Coordinate the existing 12-second send timeout, 30-second complete-message receive watchdog and relay deadlines with this feature-specific grace, so they do not destroy Connection during an allowed recovery. Hop ACKs and relay keepalives must not extend the end-to-end deadline. Keep application close/cancel and local permission processing live during that period. Keep mixed legacy timers unchanged.

A new feature-specific send path must have defined cancellation semantics. Dropping a future after a partial framed write and retrying the whole message can corrupt the stream. A writer should retain ownership of partially committed bytes, while a supervisor can close the session and prevent subsequent unauthorized work.

Transport ACKs and relay keepalives prove only their respective hop's progress. End-to-end liveness and operation completion must still come from the actual peer.

If the new network cannot reach the original relay address, including an incompatible address-family transition, migration may fail even with a stable relay. Session V2 can attach to another reachable transport. Ordinary QUIC is not a promise of simultaneous multipath or seamless migration to an arbitrary new server address.

```mermaid
stateDiagram-v2
    [*] --> Active
    Active --> Validating: Network event or lost progress
    Validating --> Active: Existing connection recovers
    Validating --> Reattaching: Transport failed and V2 allowed
    Reattaching --> Active: Authenticated attachment commits
    Validating --> Closed: Grace expires
    Reattaching --> Closed: Refused or expired
    Active --> Closed: Close or revocation
    Validating --> Closed: Close or revocation
    Reattaching --> Closed: Close or revocation
    Closed --> [*]
```

# UDP obfuscation

Test the reported ISP filtering at each stage: rendezvous, hole punching, transport handshake and established data. Compare legacy UDP, ordinary QUIC, masked QUIC and verified WSS against the same controlled infrastructure. Use packet captures at both ends to distinguish filtering from MTU/NAT failures. A connection failure by itself does not identify the blocked stage.

Ordinary QUIC changes RustDesk's wire signature but remains identifiable as QUIC. Initial packet protection uses publicly derivable keys, so it does not hide the initial TLS exchange from a classifier. Merely using port 443 or a custom ALPN does not make an application HTTP/3. [S11]

Implement a selectable Salamander-compatible outer envelope using a pinned specification and reviewed implementation. Wrap every UDP datagram from the first handshake onward. Provision the profile and high-entropy secret through verified WSS or configuration before dialing. It is an obfuscation secret, not proof of user authorization.

Quinn's abstract UDP socket interface is a plausible adapter point. The implementation must preserve UDP datagram boundaries, socket metadata, ECN and migration behavior. Disable GSO/GRO in this adapter until segmentation is implemented and tested correctly. Do not wrap an entire multi-segment buffer as if it were one datagram. Select deobfuscation profiles without binding them permanently to a client's IP or port.

Preserve QUIC's inner authentication, anti-amplification behavior and packet validation. Bound work and memory for bad packets; wrong-key traffic should not provoke verbose errors or large responses. Account for wrapper bytes in MTU and bandwidth measurements.

Keep the inner QUIC minimum at 1200 bytes. An eight-byte outer envelope makes that at least 1208 bytes of UDP payload. Do not cap the outer packet at 1200 and shrink the inner Initial below the QUIC minimum. Verify IPv6, tunnels, path MTU changes and ICMP blackholes. [S1] [S12] [S13]

For a masked-UDP-required profile, suppress the legacy rendezvous UDP, RDP probes, public STUN probes and plain QUIC attempts on that path. An established encrypted session cannot retroactively hide those setup packets.

Salamander is a first deployable profile, not a guarantee against all classification. Random-looking UDP can also be blocked. Keep verified TCP/WSS available according to policy. Defer experimental handshake fragmentation such as Gecko until captures show it is needed; it adds fragmentation/reassembly state. [S4] [S12]

# Congestion control and application queues

A usable remote desktop needs low queueing delay as well as throughput. The sender of the large flow must apply the controller. For a viewer on LTE, that is normally the relay's outgoing QUIC leg carrying host video. Changing only the viewer's sender algorithm mainly changes traffic in the other direction.

Keep these limits separate:

| Limit | Purpose |
| --- | --- |
| Congestion window and packet pacing | Protect the network path |
| QUIC flow-control credit | Bound transport receive buffers |
| Application byte/age admission | Bound queued work and stale media |
| File sink credit and completion | Respect disk/browser writer capacity and final persistence |

Set explicit per-session and global budgets across application messages, frame assembly, QUIC buffers, relay copies and file staging. Choose limits from measured maximum message/frame sizes, supported throughput and resource targets. Do not “fix” a stall by raising queues. Maximum untrusted frame lengths still apply before allocation.

The initial opaque stream must preserve every committed record. Drop/coalesce only unsent work at a layer that understands its semantics, before encryption and transport commitment. Keep existing frame-fetched feedback. On capacity collapse, reduce generated video bitrate and, when needed, frame rate/resolution. Stale dependent encoded frames require decoder recovery; the relay cannot safely remove them from ciphertext.

Keep transport RTT, application queue age, decoder/frame age, bytes in flight and delivery rate as separate metrics. `TestDelay` currently includes queueing and must not be replaced by a low QUIC RTT value. On a real path change, reset the feature-specific path baseline conservatively while retaining user image-quality preferences. [R12]

BBR evaluation must include radio-like loss and congestive loss separately, burst loss, ACK compression, asymmetric uplink, abrupt capacity reduction, idle-to-keyframe bursts and competing TCP traffic. Promote an algorithm only if useful goodput improves without unacceptable input latency, memory growth or starvation.

# Session V2 for transport replacement

Implement this phase before promising that UDP-to-TCP fallback preserves an authorized session. The current recent-session cache stores login convenience state; it does not own the original Connection, file jobs or replay state. A session ID is not a credential. [R10]

Scope the retained-session owner to negotiated V2 sessions. Preserve the full legacy path when V2 is absent. Use a stable logical session handle whose attachments can change, while keeping its host permission state and resource ownership intact.

After a fully authenticated peer login, create a random, memory-only resume capability for the current live session generation. It remains valid while that authorized session is active; once detached, its validity is bounded by the recovery grace. This lets a long-running session recover from its first outage without relying on a token that expired hours earlier. Bind its proof to host identity, viewer/session identity, server authority, connection purpose, fresh challenge, new attachment transcript and the current session generation. Do not reuse a trusted-device bearer credential as this capability.

Commit replacement through an exclusive attachment epoch. A stale attachment cannot execute actions after the new epoch commits. Keep one active owner. Make commit/retry idempotent for an authenticated attempt ID, and define capability rotation when the final acknowledgement is lost. A retry of the committed attempt may recover its result; it must not create a second attachment or restore an old epoch. Rotate resume material through that contract, and invalidate it on explicit disconnect, session expiry, policy revocation or host restart. Account/credential changes must follow the deployed authorization model; do not derive identity from a mutable username.

Use current host permissions after attach. A cached permission snapshot cannot restore access removed while detached. Wire relevant cancellation/revocation events into the retained session, and distinguish session termination from a temporary path failure. If address allowlists apply to every path, validate the new address and update audit metadata. The socket's transport peer address is the relay, not the viewer's originating address; use verified origin metadata or reject a migration the deployment cannot authorize.

Define logical record IDs, acknowledgement points and duplicate suppression before replaying any application data. For input, an acknowledgement must distinguish accepted/enqueued actions from transport receipt. The host must retain enough bounded state to prevent duplicate side effects while the session lives. A host crash ends that guarantee; do not claim exactly-once continuation across lost host state.

Keep key/button transitions reliable and ordered. Coalesce only eligible unsent pointer motion. Do not replay a backlog of clicks or paste actions generated while offline. Define release/resynchronization for held keys and mouse buttons.

For files, resume from an explicit receiver-confirmed byte offset or deduplicate logical records before append. The existing `offset_blk` is used as a byte offset, and overwrite/resume confirmation is not a per-block credit protocol. Normal block writing does not already deduplicate the `blk_id` field. Verify exact sizes and hashes. Count compressed wire bytes and decompressed sink bytes separately. [R16] [R17]

Use fresh attachment crypto with explicit domain separation and key/nonce state. Never reset sequential counters under a reused key, or replay old ciphertext into a fresh legacy FramedStream. Disable 0-RTT for login, attach, input, file mutation and other side effects. [R15] [S11]

# Media lanes after reliable continuity

A single QUIC stream retains head-of-line delay within that stream. It is sufficient for the first mobility release, but it does not provide the full latency benefit of independent streams.

Negotiate a later peer protocol with these semantics:

| Traffic | Delivery contract |
| --- | --- |
| Authentication, permissions and session control | Reliable ordered, promptly scheduled |
| Key/button transitions and commands | Reliable ordered with logical sequencing |
| Absolute pointer motion | Coalesce eligible unsent positions; preserve event ordering around clicks |
| File data | Separate reliable streams with receiver/sink credit |
| Video and audio | First separate reliable delivery; later deadline-aware media datagrams where supported |

Independent streams still share congestion control and connection flow control. Reserve scheduling opportunities for control and prevent bulk file data from consuming the whole connection budget.

Before using QUIC DATAGRAM for encoded media, define frame and fragment IDs, codec/dependency metadata, bounded reassembly, expiration, feedback and keyframe recovery. DATAGRAM shares congestion control but supplies neither reliability nor receiver flow control. Arbitrarily dropping current protobuf fragments is unsafe. [R9] [S14]

Each independent encrypted lane needs unique subkeys or an authenticated lane/sequence nonce construction. Copying the current sequential cipher state to several lanes can reuse nonces or break decryption. Preserve peer encryption across the relay after introducing lanes; hop TLS alone is insufficient.

# Implementation milestones for Codex

| Milestone | Main files or new modules | Completion condition |
| --- | --- | --- |
| P0 Baseline and protocol notes | New `docs/transport-v2.md`; focused diagnostics in existing transport/QoS hooks | Reproducible baseline captures and timing/buffer measurements; exact dependencies/toolchains recorded |
| P1 Preferences and capabilities | `libs/base/src/config/keys.rs`, `src/common.rs`, feature-specific policy module, `src/client.rs`, `src/rendezvous_mediator.rs`, Flutter settings/bridge; both rendezvous proto pins | Service-visible host policy; truthful status; legacy fallback; one winning relay attachment/login |
| P2 QUIC relay and migration | Optional shared `hbb_common/src/quic.rs`, native `src/transport_v2/`, new server `src/quic_relay.rs`, thin hbbs/hbbr hooks, platform callbacks | Same QUIC connection survives tested address changes; application session stays authorized; bounded cancellable I/O; CUBIC baseline |
| P3 Masked UDP and mixed bridge | QUIC socket adapter, secure bootstrap, relay framing/admission, configuration/UI | First-packet masking, no clear UDP probes in required mode, released-host bridge validation |
| P4 Authenticated session replacement | V2 session owner/attach protocol and host hooks; logical record framing; peer message protocol | UDP-to-TCP/new-QUIC replacement retains session without duplicate input/files or stale permissions |
| P5 Separate media and bulk traffic | Negotiated lane protocol, host scheduling and VideoQoS, decoder recovery | Control remains responsive during video/files; unique crypto state per lane; bounded useful media age |
| P6 BBR experiment and rollout | Pinned transport-library integration, diagnostics, benchmark profiles | Verified pacing integration and measured advantage; clear controller/version labels; reversible rollout |

P2 must resolve the toolchain and local-path-reset checks before integration expands. P3 should include obfuscation early because it is part of the user's stated network requirement. P4 is required for the full continuity contract; ship P2/P3 only with the narrower migration promise.

Avoid broad trait rewrites. The initial `QuicDuplex` adapter should reuse existing framing. Put policy and recovery state beside the new feature. Add only necessary hooks to shared code. Update the client and server hbb_common pins with compatible wire changes and review their exact commit ranges.

Do not regenerate flutter_rust_bridge locally. Follow AGENTS.md: write the committed Web bridge counterpart as appropriate, and use the project's CI generation path for native bridge outputs. A browser placeholder should report unsupported native features honestly. Add CI coverage for the new feature; a feature flag absent from every test job provides no verification. [R1]

# Acceptance tests and measurements

Run the network harness in isolated test namespaces/VMs, then repeat the important cases on actual LTE Cat.1, weak LTE and weak 2.4 GHz Wi-Fi. Do not shape a production interface or touch customer sessions.

Use recorded parameters and random seeds. Compare the existing KCP profile, KCP with congestion control, current patched WebRTC, TCP/WSS and new QUIC CUBIC. Add BBR only after its implementation check.

## Network matrix

| Scenario | Required observation |
| --- | --- |
| 150, 500 and 1500 ms RTT; jitter and asymmetric uplink | Responsive control, bounded buffers, no unstable bitrate oscillation |
| 0.5%, 2% and 5% independent loss; burst loss; packet reordering | Distinguish random loss from congestion; compare useful goodput and input delay |
| Capacity changes from 5 Mbit/s to 256 kbit/s, then recovers | Sending and encoding adapt; no prolonged queue growth or stale burst |
| NAT source-port change without OS event | Same connection validates and continues |
| Viewer Wi-Fi to LTE and reverse | No new host login during same-connection migration |
| Host changes networks; both endpoints change | Both outbound relay connections recover independently where the relay remains reachable |
| 0.5, 3, 10 and 45 seconds of blackhole | Recovery within the defined grace or an explicit terminal outcome |
| UDP blocked after connection | P2/P3 report ordinary reconnect; P4 attaches an allowed TCP/WSS path without rebuilding the logical session |
| IPv4, IPv6, address-family change, smaller MTU and blocked ICMP | Correct migration/reattachment choice; no hidden fragmentation requirement |
| Wrong obfuscation key and malformed datagrams | Bounded work, no authentication bypass, no large unauthenticated response |
| ISP capture comparison | Identify which handshake stage succeeds or fails; no universal bypass claim |

The rates and losses are test inputs, not a statement of the modem's rated capability.

## Correctness matrix

- New peer/new server, new peer/old server, released peer/new relay, and complete legacy operation.

- TCP and QUIC become ready together: one selected attachment, no same-UUID self-pairing, one login prompt.

- Pairing request and peer-handshake bytes arrive in one read: no read-ahead loss.

- Bidirectional forwarding during a blocked bulk send: reverse control and local cancellation remain serviceable.

- Local cancel, permission change and terminal revocation during recovery: no later execution of queued forbidden actions.

- Address-restricted deployment moves to a disallowed source: documented policy enforced.

- Held keys/buttons and attachment races: no duplicate click and no stuck input.

- Clipboard and large-frame reassembly through migration: no cipher/framing desynchronization.

- Released native host streaming video during viewer migration: measured legacy timeout envelope.

- Zero-length file, incompressible file and compressible file of 256 MiB plus 17 bytes: exact final size and SHA-256 on both ends, including interruption.

- Where browser transfer is involved, completion follows its real writable close; transport receipt or relay ACK is insufficient.

- Feature disabled: existing runtime paths remain unchanged.

## Proposed release criteria

Measure separately from route availability, not from the start of an outage that has no working alternative:

- Schedule an OS-triggered recovery attempt within 100 ms of receiving the usable-route notification, excluding OS callback latency.

- In the deterministic migration tests, target useful traffic recovery within `max(1 second, 4 * new_path_RTT)` after a working path is available. Publish failures and tune from evidence.

- Local close/permission processing remains responsive during blocked sends; test a 250 ms local-processing target. Remote notification cannot arrive during a complete outage.

- No duplicate application side effects and exact file hashes.

- All explicitly budgeted buffers remain within their limits during long degradation and repeated switching.

- Once media lanes are enabled, target additional p95 interactive delay below 150 ms relative to the same impaired path at idle, while file transfer runs. Treat this as an engineering target and report the achieved result.

- Publish p50/p95/p99 input-to-visible-response delay, recovery interval, oldest frame age, useful goodput, transmitted/retransmitted bytes, RTT, queue age, bytes in flight, memory, and competing-flow behavior.

- Count peer logins and host session IDs to prove continuity. A hidden reconnect that happens quickly does not pass migration acceptance.

# Final implementation review

Codex should deliver small dependent changes and report which milestones are complete. For each change, include the exact existing files and runtime paths affected, why those modifications are necessary, test evidence and the remaining compatibility limits.

Verify that disabled/unsupported behavior still uses the old implementation. Keep protocol additions and dependency bumps narrow. Do not fold unrelated transport, security or UI cleanup into these changes.

Start with P0 and P1, plus the isolated P2 toolchain/rebind prototype. The first useful release combines preferences, a bounded QUIC relay path, event-driven migration, masked UDP and the tested legacy bridge. Complete P4 before advertising uninterrupted logical sessions when recovery requires a different transport connection.

# Sources

Repository sources are pinned to the inspected revisions.

- [R1] [Repository instructions and layout](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/AGENTS.md), plus [Cargo manifest](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/Cargo.toml).

- [R2] [Owned dependency pins and server linkage](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/docs/owned-dependencies.md).

- [R3] [Server submodule definition](https://github.com/tony-cloud/rustdesk-server/blob/ed3a76b063a1abf66a439d12f861fef725de28e1/.gitmodules).

- [R4] [Client candidate creation and transport selection](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/client.rs#L220-L655).

- [R5] [Viewer recovery loop](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/client/io_loop.rs#L355-L387).

- [R6] [Network option defaults](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/common.rs#L1278-L1317), [congestion option](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/common.rs#L2698-L2712), and [punch probes](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/common.rs#L2851-L2870).

- [R7] [KCP adapter and UDP pump](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/kcp_stream.rs#L29-L191).

- [R8] [Locked KCP turbo settings](https://github.com/rustdesk-org/kcp-sys/blob/938eda3e5e9757a612385503af7a6cb1189b2cdd/src/ffi_safe.rs#L36-L46) and [endpoint queues](https://github.com/rustdesk-org/kcp-sys/blob/938eda3e5e9757a612385503af7a6cb1189b2cdd/src/endpoint.rs).

- [R9] [WebRTC configuration and reliable data channel](https://github.com/tony-cloud/hbb_common/blob/c5fd3524562e9675759d9a9be8c10520c1596484/src/webrtc.rs#L630-L775).

- [R10] [Host connection state, timers, authorization and cleanup](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/server/connection.rs).

- [R11] [Relay pairing and forwarding](https://github.com/tony-cloud/rustdesk-server/blob/ed3a76b063a1abf66a439d12f861fef725de28e1/src/relay_server.rs#L425-L560).

- [R12] [Video QoS](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/server/video_qos.rs) and [frame-fetched flow control](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/server/video_service.rs#L1009-L1022).

- [R13] [Host transport decision](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/rendezvous_mediator.rs#L1147-L1208) and [server signaling contract](https://github.com/tony-cloud/rustdesk-server/blob/ed3a76b063a1abf66a439d12f861fef725de28e1/docs/rendezvous-signaling.md).

- [R14] [Release toolchain pins](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/.github/workflows/flutter-build.yml#L17-L20).

- [R15] [Framed byte stream and encryption](https://github.com/tony-cloud/hbb_common/blob/c5fd3524562e9675759d9a9be8c10520c1596484/src/tcp.rs) and [stream metadata behavior](https://github.com/tony-cloud/hbb_common/blob/c5fd3524562e9675759d9a9be8c10520c1596484/src/stream.rs).

- [R16] [File protocol](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/libs/base/protos/message.proto#L452-L458) and [file implementation](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/libs/base/src/fs.rs).

- [R17] [Download writer and resume validation](https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/libs/base/src/fs/download.rs).

- [S1] [RFC 9000, QUIC transport, migration and MTU](https://www.rfc-editor.org/rfc/rfc9000.html).

- [S2] [RFC 9002, loss detection, congestion control and pacing](https://www.rfc-editor.org/rfc/rfc9002.html).

- [S3] [IETF BBR congestion control draft 07](https://datatracker.ietf.org/doc/html/draft-ietf-ccwg-bbr-07).

- [S4] [Hysteria server configuration and congestion modes](https://v2.hysteria.network/docs/advanced/Full-Server-Config/).

- [S5] [Quinn published manifest](https://docs.rs/crate/quinn/latest/source/Cargo.toml) and [pinned workspace manifest](https://github.com/quinn-rs/quinn/blob/eaec0db4bcb698f76df736d89938743c88a2ad5f/Cargo.toml).

- [S6] [Quinn BBR API warning](https://docs.rs/quinn/latest/quinn/congestion/struct.Bbr.html) and [pinned BBR implementation](https://github.com/quinn-rs/quinn/blob/eaec0db4bcb698f76df736d89938743c88a2ad5f/quinn-proto/src/congestion/bbr/mod.rs).

- [S7] [Pinned generic pacer](https://github.com/quinn-rs/quinn/blob/eaec0db4bcb698f76df736d89938743c88a2ad5f/quinn-proto/src/connection/pacing.rs).

- [S8] [Pinned send path and migration/reset implementation](https://github.com/quinn-rs/quinn/blob/eaec0db4bcb698f76df736d89938743c88a2ad5f/quinn-proto/src/connection/mod.rs).

- [S9] [Pinned runtime rebind handling](https://github.com/quinn-rs/quinn/blob/eaec0db4bcb698f76df736d89938743c88a2ad5f/quinn/src/connection.rs).

- [S10] [Quinn endpoint rebind API](https://docs.rs/quinn/latest/quinn/struct.Endpoint.html).

- [S11] [RFC 9001, QUIC Initial protection and 0-RTT replay](https://www.rfc-editor.org/rfc/rfc9001.html).

- [S12] [Hysteria packet obfuscation specification](https://v2.hysteria.network/docs/developers/Protocol/).

- [S13] [Quinn abstract UDP socket interface](https://docs.rs/quinn/0.11.12/quinn/trait.AsyncUdpSocket.html).

- [S14] [RFC 9221, QUIC DATAGRAM](https://www.rfc-editor.org/rfc/rfc9221.html).

[R1]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/AGENTS.md
[R2]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/docs/owned-dependencies.md
[R3]: https://github.com/tony-cloud/rustdesk-server/blob/ed3a76b063a1abf66a439d12f861fef725de28e1/.gitmodules
[R4]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/client.rs#L220-L655
[R5]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/client/io_loop.rs#L355-L387
[R6]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/common.rs#L1278-L1317
[R7]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/kcp_stream.rs#L29-L191
[R8]: https://github.com/rustdesk-org/kcp-sys/blob/938eda3e5e9757a612385503af7a6cb1189b2cdd/src/ffi_safe.rs#L36-L46
[R9]: https://github.com/tony-cloud/hbb_common/blob/c5fd3524562e9675759d9a9be8c10520c1596484/src/webrtc.rs#L630-L775
[R10]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/server/connection.rs
[R11]: https://github.com/tony-cloud/rustdesk-server/blob/ed3a76b063a1abf66a439d12f861fef725de28e1/src/relay_server.rs#L425-L560
[R12]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/server/video_qos.rs
[R13]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/src/rendezvous_mediator.rs#L1147-L1208
[R14]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/.github/workflows/flutter-build.yml#L17-L20
[R15]: https://github.com/tony-cloud/hbb_common/blob/c5fd3524562e9675759d9a9be8c10520c1596484/src/tcp.rs
[R16]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/libs/base/protos/message.proto#L452-L458
[R17]: https://github.com/tony-cloud/rustdesk/blob/12086743338ebd683bd8f7b4b9670c85fa088c54/libs/base/src/fs/download.rs
[S1]: https://www.rfc-editor.org/rfc/rfc9000.html
[S2]: https://www.rfc-editor.org/rfc/rfc9002.html
[S3]: https://datatracker.ietf.org/doc/html/draft-ietf-ccwg-bbr-07
[S4]: https://v2.hysteria.network/docs/advanced/Full-Server-Config/
[S5]: https://docs.rs/crate/quinn/latest/source/Cargo.toml
[S6]: https://docs.rs/quinn/latest/quinn/congestion/struct.Bbr.html
[S7]: https://github.com/quinn-rs/quinn/blob/eaec0db4bcb698f76df736d89938743c88a2ad5f/quinn-proto/src/connection/pacing.rs
[S8]: https://github.com/quinn-rs/quinn/blob/eaec0db4bcb698f76df736d89938743c88a2ad5f/quinn-proto/src/connection/mod.rs
[S9]: https://github.com/quinn-rs/quinn/blob/eaec0db4bcb698f76df736d89938743c88a2ad5f/quinn/src/connection.rs
[S10]: https://docs.rs/quinn/latest/quinn/struct.Endpoint.html
[S11]: https://www.rfc-editor.org/rfc/rfc9001.html
[S12]: https://v2.hysteria.network/docs/developers/Protocol/
[S13]: https://docs.rs/quinn/0.11.12/quinn/trait.AsyncUdpSocket.html
[S14]: https://www.rfc-editor.org/rfc/rfc9221.html


