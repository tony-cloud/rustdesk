# RustDesk QUIC transport prototype

This standalone Cargo workspace exercises a single reliable bidirectional QUIC
stream on ephemeral IPv4 loopback sockets. It runs inside the caller's Tokio
runtime. RustDesk's production transport selection and session lifecycle are
outside this workspace.

The client builds a trust store from the supplied CA and verifies the TLS server
name. Both endpoints use TLS 1.3 with rustls and ring, with early data disabled.
The prototype uses paced CUBIC, disables QUIC DATAGRAM, and sets 64 KiB limits
for the connection send window and connection and stream receive windows. The
I/O adapter delegates directly to Quinn without an extra byte queue.

Each client owns one endpoint. `Client::rebind` opens a fresh UDP socket and
moves that endpoint to it while the caller keeps the same connection and stream
handles. The listener grants one bidirectional stream for the lifetime of the
connection and accepts it once the client sends its first bytes.
`ConnectionControl::close` closes the transport and wakes a blocked writer.
Quinn can still yield buffered bytes after close, so the application must stop
dispatching buffered records after cancellation or revocation. Callers can
cancel a pending single write. If a multi-write record is partially written,
carry its byte offset forward or close the connection before sending another
record.

## Run the loopback checks

From the RustDesk repository root:

```sh
cargo test --manifest-path tools/quic-prototype/Cargo.toml --locked
```

The tests generate a local CA and server certificate, then verify:

- Data travels in both directions before and after the client changes its UDP
  port. The server observes the new port and both original connection and stream
  identities remain the same.
- A server certificate issued by the trusted CA is rejected for an unrelated
  server name.
- An unread receiver exhausts the configured flow-control credit. The client can
  cancel a blocked write, and connection close wakes a pending write.

The manifest declares Rust 1.85 and pins Quinn 0.11.12, quinn-proto 0.11.19,
and quinn-udp 0.5.16. This directory owns its lockfile, which also resolves
Tokio 1.54.1, rustls 0.23.47, and ring 0.17.14.
All three checks passed on `aarch64-apple-darwin` with Rust 1.85.0 and 1.90.0.

## Scope of the migration check

The test covers a client port change on a live QUIC connection. Route changes
between interfaces, congestion-state reset, NAT behavior, and recovery after the
QUIC connection expires need separate validation. Native network notifications,
relay pairing, peer login, application watchdogs, and reattachment after a
terminal loss are outside the prototype.
