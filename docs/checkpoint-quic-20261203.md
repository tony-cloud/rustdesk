# Native QUIC checkpoint, 2026-12-03

The current request adds a UDP transport and requires silent recovery of the existing authorized session. During a recoverable outage the viewer keeps the last real frame, permissions, focus and session. An address change can preserve one QUIC connection. A replacement connection requires Session V2. The repository design specifies separate acceptance for each. [Design and implementation stages](design-quic-transport.md) · [Referenced proposal](reference-quic-plan-20261203.md)

| Checkout | Design baseline |
| --- | --- |
| RustDesk | `e96bd354a1478fb27814326180061cf0f1a649bb` |
| Client hbb_common | `204766a354154a4045ced6241a7bc8154734afca` |
| RustDesk server | `62c00534b0657583c9ca8c2638a7e557c897f263` |
| Server hbb_common | `dd6f4bd3bc1402b3912603fb95702bbe837af1f1` |

The archived proposal (`c04a50584`), reviewed preference policy (`562868c61`) and reviewed isolated prototype (`5c9dec9f6`) were pushed to the client feature branch. Four config tests passed on Rust 1.90. Three loopback tests passed on both Rust 1.85 and 1.90 against the same prototype sources, covering same-stream client rebind, wrong-hostname refusal and cancellation of a blocked writer. The prototype locks Quinn 0.11.12, quinn-proto 0.11.19 and quinn-udp 0.5.16.

The matching schemas are committed and pushed in client hbb_common `99e8e1a` and server hbb_common `f32ff2e`. Descriptor checks preserved every legacy field and enum value. Four wire round-trip checks passed, including an old descriptor ignoring the new Prepare envelope. Locked offline compilation passed for both shared-library checkouts. Evidence is under `/private/tmp/quic-rendezvous-schema-check`. Work has started on the default-off server foundation. The production client and relay have no negotiated QUIC session yet. Released-host compatibility, native app migration, Session V2, impaired networks and hardware still require separate acceptance.

Protocol review narrowed the first configured route to two upgraded native endpoints, a dedicated certificate-verified WSS listener and one unmasked QUIC relay. A host proves its operator-enrolled device key on an independent registration. The same registration supplies both the grant's signed identity and the writer that receives the invitation. The host checks the actual login purpose before password or MFA. Mixed legacy hosts and policies requiring attested data-path origin remain gated. These decisions fit the assigned V1 protobuf tags.

The previous transfer-permission retry and W4 console handoff remain unverified. Their scripts and logs were retained. The cleanup checker reported that the earlier API process (PID 61544) and VM SSH listener (port 23559) stopped, with no active workers from those fixtures. It retained the VM disk. Keep at least 15 GiB of host free space for large builds and network fixtures. Resume the outstanding checks from their own evidence when that work continues. [Previous checkpoint](checkpoint-20261202.md)
