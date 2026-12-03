# quiche transport qualification

This standalone Cargo workspace uses unmodified quiche 0.30.1 with its default
BoringSSL provider. The lock resolves `boring` and `boring-sys` 5.6.1 with
[BoringSSL d3bf4795](https://github.com/google/boringssl/commit/d3bf4795ad5b79d646cddf2fec687da5b9b502db).
The fixture binds ephemeral IPv4 loopback ports and generates a fresh local CA
and server certificate for each test.

```sh
cargo +1.90.0 test --manifest-path tools/quiche-prototype/Cargo.toml --locked -- --nocapture
```

The migration check exchanges bytes in both directions on client stream 0. It
pauses candidate-socket reads while changing the client source port, verifies
that authenticated stream data already readable inside quiche stays behind the
relay's validation gate, and then waits for both peers to report validation of
the exact new tuple. The original stream delivers those bytes and newly written
bytes in both directions. Each endpoint drives one quiche connection with Tokio
UDP sockets and timers. CUBIC and PMTU discovery are enabled, and packet sends
wait for `SendInfo.at`. The test reports loopback recovery statistics.

The client uses a provisioned CA and a DNS name, with TLS 1.3 supplied by quiche.
A wrong name and an unrelated CA both fail before the connection is established.
The fixture uses ALPN `rustdesk-relay/1`, one client-initiated bidirectional
stream, and zero unidirectional streams. It leaves early data and DATAGRAM
disabled.

Each leg allows up to 4 KiB in a Tokio duplex pipe and one 4 KiB driver block in
each direction. QUIC connection and stream receive windows are capped at 16 KiB
and 8 KiB, respectively. The backpressure test parks a writer by leaving the
receiver unread, cancels a single pending write, exchanges reverse traffic,
and checks the delivered bytes before testing that local close wakes a parked
writer within 250 ms.

All three transport checks passed on `aarch64-apple-darwin` with Rust 1.90.0.
The writer parked after 20,480 accepted bytes and woke on close in 679 µs.
Both endpoints recorded a 13,500-byte congestion window and 1,350-byte PMTU
after migration. The run produced no future pacing deadlines on loopback.

The optional final-link check builds `native-tls` and OpenSSL into the quiche
test binary. It connects a verified `native-tls` TCP client to a server that
uses OpenSSL and exchanges bytes before completing a quiche handshake.

```sh
cargo +1.90.0 test --manifest-path tools/quiche-prototype/Cargo.toml --locked \
  --features openssl-coexistence -- --nocapture
```

On `aarch64-apple-darwin` with Rust 1.90.0 and Homebrew OpenSSL 3.6.3, the
combined link failed. BoringSSL's `libssl.a` and `libcrypto.a` came first in the
search path and lacked symbols required by the OpenSSL calls. In a diagnostic
run, distinct names for the OpenSSL dylibs let the binary link, but a direct
`openssl::version()` call returned `BoringSSL`. The diagnostic exposed runtime
symbol interposition as well as the archive search conflict.

The fixture covers one connection and one in-flight port change. A partially
accepted write spanning takeover, packaged client and relay linkage, Linux
vendored OpenSSL and musl, independent capacity and RTT changes, NAT rebinding,
real interface changes, mobile builds, and deployed session continuity require
separate qualification.
