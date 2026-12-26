use super::{lan_pins, ForwardTransport, Interface};
use base::message_proto::{message, Message, PublicKey};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    config::{self, Config, CONNECT_TIMEOUT},
    protobuf::Message as _,
    sodiumoxide::crypto::sign,
    tcp::{self, FramedStream},
    timeout,
    tokio::task::spawn_blocking,
    ResultType, Stream,
};
use std::net::{IpAddr, SocketAddr};

pub(crate) fn is_lan_target(peer: &str) -> bool {
    peer.get(..4)
        .is_some_and(|s| s.eq_ignore_ascii_case("lan:"))
}

pub(crate) fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local() || ip.is_loopback(),
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.segments()[0] & 0xfe00 == 0xfc00
                || ip.segments()[0] & 0xffc0 == 0xfe80
                || ip.to_ipv4_mapped().is_some_and(|ip| is_lan_ip(ip.into()))
        }
    }
}

pub(crate) fn parse(peer: &str) -> ResultType<SocketAddr> {
    let Some(mut addr) = peer
        .get(4..)
        .filter(|_| is_lan_target(peer))
        .and_then(|s| s.parse::<SocketAddr>().ok())
    else {
        bail!("Use lan:IP:port or lan:[IPv6]:port");
    };
    ensure!(
        addr.port() != 0 && is_lan_ip(addr.ip()),
        "Encrypted LAN requires a local IP address and a nonzero port"
    );
    if let SocketAddr::V6(v6) = addr {
        if let Some(ip) = v6.ip().to_ipv4_mapped() {
            addr = SocketAddr::new(ip.into(), v6.port());
        }
    }
    Ok(addr)
}

pub(super) async fn connect(
    peer: &str,
    transport: ForwardTransport,
    interface: impl Interface,
) -> ResultType<(Stream, Vec<u8>)> {
    let endpoint = parse(peer)?;
    ensure!(!config::is_incoming_only(), "Incoming only mode");
    ensure!(
        matches!(
            transport,
            ForwardTransport::Auto
                | ForwardTransport::Tcp
                | ForwardTransport::PreferTcp
                | ForwardTransport::PreferUdp
        ) && !interface.is_force_relay()
            && !Config::is_proxy()
            && Config::get_socks().is_none()
            && !config::use_ws(),
        "Encrypted LAN requires direct TCP without a relay or proxy"
    );
    let lc = interface.get_lch();
    {
        let login = lc.read().unwrap();
        ensure!(
            login.get_id() == peer && login.other_server.is_none() && login.switch_uuid.is_none(),
            "Invalid encrypted LAN target"
        );
    }
    // connect_tcp_local can route through a newly configured proxy after the policy check.
    let mut stream = Stream::Tcp(FramedStream::new(endpoint, None, CONNECT_TIMEOUT).await?);
    let (id, public_key) = handshake(&mut stream).await?;
    let host = id.clone();
    let known = spawn_blocking(move || lan_pins::check(endpoint, &host, &public_key)).await?;
    if !matches!(known, Ok(true)) {
        let mismatch = match known {
            Err(error) => match error.downcast::<lan_pins::PinMismatch>() {
                Ok(previous) => Some(previous),
                Err(error) => return Err(error),
            },
            Ok(_) => None,
        };
        let confirmed = interface
            .confirm_lan_fingerprint(
                &endpoint.to_string(),
                &id,
                &crate::pk_to_fingerprint(public_key.to_vec()),
                mismatch.is_some(),
            )
            .await?;
        if let Some(previous) = mismatch {
            if !confirmed {
                return Err(previous.into());
            }
            spawn_blocking(move || lan_pins::forget_changed(endpoint, &previous)).await??;
            bail!("Saved fingerprint removed. Reconnect to review the new fingerprint.");
        }
        ensure!(confirmed, "LAN host fingerprint was not accepted");
        let host = id.clone();
        spawn_blocking(move || lan_pins::accept(endpoint, &host, &public_key)).await??;
    }
    lc.write().unwrap().lan_host_id = Some(id);
    Ok((stream, public_key.to_vec()))
}

async fn read_message(stream: &mut Stream) -> ResultType<Message> {
    let bytes = stream
        .next()
        .await
        .context("Missing encrypted LAN handshake")??;
    Ok(Message::parse_from_bytes(&bytes)?)
}

async fn handshake(stream: &mut Stream) -> ResultType<(String, [u8; 32])> {
    stream.set_max_packet_length(4096);
    let result = timeout(CONNECT_TIMEOUT, async {
        let hello = read_message(stream).await?;
        let Some(message::Union::PublicKey(key)) = hello.union.as_ref() else {
            bail!("Expected an encrypted LAN host key");
        };
        ensure!(
            key.symmetric_value.is_empty() && key.kx_version == 0,
            "Invalid encrypted LAN host key"
        );
        let key = sign::PublicKey::from_slice(&key.asymmetric_value)
            .context("Invalid encrypted LAN host key")?;
        let Some(message::Union::SignedId(signed)) = read_message(stream).await?.union else {
            bail!("Missing signed LAN host identity");
        };
        let (id, ephemeral, dtls, advertised) = crate::decode_id_pk_dtls(&signed.id, &key)?;
        ensure!(
            crate::is_valid_untrusted_peer_id(&id)
                && id
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
                && dtls.is_empty(),
            "Invalid LAN host identity"
        );
        let picked = tcp::kx_version_for(advertised);
        ensure!(picked == 1, "Unsupported encrypted LAN key exchange");
        let (asymmetric_value, symmetric_value, secret) =
            crate::create_symmetric_key_msg(ephemeral);
        let mut reply = Message::new();
        reply.set_public_key(PublicKey {
            asymmetric_value,
            symmetric_value,
            kx_version: picked,
            ..Default::default()
        });
        stream.send(&reply).await?;
        stream.set_negotiated_key(
            secret,
            true,
            &tcp::KxTranscript {
                initiator_pk: &reply.public_key().asymmetric_value,
                responder_pk: &ephemeral,
                advertised,
                picked,
            },
        )?;
        // A replayed signed identity alone cannot produce this encrypted confirmation.
        ensure!(
            stream.is_secured() && read_message(stream).await? == hello,
            "Encrypted LAN host confirmation failed"
        );
        Ok((id, key.0))
    })
    .await??;
    stream.set_max_packet_length(usize::MAX);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{Hash, LoginRequest, SignedId};
    use hbb_common::{rendezvous_proto::IdPk, tokio};

    #[test]
    fn encrypted_lan_only_accepts_explicit_local_endpoints() {
        for (target, expected) in [
            ("lan:192.168.1.3:21120", "192.168.1.3:21120"),
            ("lan:[fd00::1]:21120", "[fd00::1]:21120"),
            ("lan:[::ffff:127.0.0.1]:21120", "127.0.0.1:21120"),
        ] {
            assert_eq!(parse(target).unwrap().to_string(), expected);
        }
        for target in [
            "lan:localhost:21120",
            "lan:10.1.1.1:0",
            "lan:10.1.1.1:21120@server",
            "lan:8.8.8.8:21120",
            "lan:[::ffff:8.8.8.8]:21120",
            "lan:[::]:21120",
            "LAN:192.168.1.3",
        ] {
            assert!(is_lan_target(target) && parse(target).is_err(), "{target}");
        }
        assert!(!is_lan_target("192.168.1.3:21118"));
    }

    async fn pair() -> (Stream, Stream) {
        let listener = tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (host, peer) = listener.accept().await.unwrap();
        (Stream::from(client, addr), Stream::from(host, peer))
    }

    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn encrypted_lan_verifies_the_host_and_exchanges_encrypted_messages() {
        let (mut client, mut host) = pair().await;
        let (pk, sk) = sign::gen_keypair();
        let (result, accepted) = tokio::join!(
            handshake(&mut client),
            crate::server::secure_lan_handshake(
                &mut host,
                "123456789",
                (sk.0.to_vec(), pk.0.to_vec())
            )
        );
        accepted.unwrap();
        let (id, key) = result.unwrap();
        assert_eq!((id.as_str(), key), ("123456789", pk.0));
        assert!(client.is_secured() && host.is_secured());
        let mut login = Message::new();
        login.set_login_request(LoginRequest {
            username: id,
            ..Default::default()
        });
        client.send(&login).await.unwrap();
        assert_eq!(read_message(&mut host).await.unwrap(), login);
    }

    #[tokio::test]
    async fn encrypted_lan_sends_nothing_to_plaintext_or_wrongly_signed_hosts() {
        let (public, _) = sign::gen_keypair();
        let (_, other) = sign::gen_keypair();
        let mut hello = Message::new();
        hello.set_public_key(PublicKey {
            asymmetric_value: public.0.to_vec().into(),
            ..Default::default()
        });
        let mut signed = Message::new();
        let data = IdPk {
            id: "123456789".into(),
            pk: vec![1; 32].into(),
            kx_version: 1,
            ..Default::default()
        };
        signed.set_signed_id(SignedId {
            id: sign::sign(&data.write_to_bytes().unwrap(), &other).into(),
            ..Default::default()
        });
        let mut plain = Message::new();
        plain.set_hash(Hash::new());
        for frames in [vec![plain], vec![hello, signed]] {
            let (mut client, mut host) = pair().await;
            for frame in frames {
                host.send(&frame).await.unwrap();
            }
            assert!(handshake(&mut client).await.is_err());
            drop(client);
            assert!(timeout(3000, host.next()).await.unwrap().is_none());
        }
    }
}
