use crate::{session, Settings};
use base::message_proto::{message, Message, SignedId};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    base64::{engine::general_purpose::STANDARD, Engine},
    bytes::{Bytes, BytesMut},
    config::RELAY_PORT,
    protobuf::Message as _,
    rendezvous_proto::{
        register_pk_response, rendezvous_message::Union, ControlPermissions, IdPk, KeyExchange,
        KxParams, RegisterPk, RelayResponse, RendezvousMessage, RequestRelay,
    },
    socket_client::check_port,
    sodiumoxide::crypto::{box_, secretbox, sign},
    tcp::{self, KxTranscript},
    throttled_log, try_into_v4,
    uuid::Uuid,
    AddrMangle, ResultType, Stream,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    sync::Semaphore,
    time::{sleep, timeout, Instant},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LOG_INTERVAL: Duration = Duration::from_secs(30);

pub async fn run(settings: Arc<Settings>) -> ResultType<()> {
    // Keep the limit across registration reconnects and acquire it before spawning.
    let sessions = Arc::new(Semaphore::new(2));
    let mut backoff = 1;
    loop {
        let start = Instant::now();
        if let Err(err) = listen(&settings, &sessions).await {
            throttled_log!(LOG_INTERVAL, warn, "Rendezvous connection failed: {err:#}");
        }
        if start.elapsed() > Duration::from_secs(60) {
            backoff = 1;
        }
        sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

async fn connect(endpoint: &str) -> ResultType<Stream> {
    let socket = TcpStream::connect(endpoint).await?;
    socket.set_nodelay(true)?;
    let local = socket.local_addr()?;
    let mut stream = Stream::from(socket, local);
    stream.set_max_packet_length(64 * 1024);
    stream.set_send_timeout(10_000);
    Ok(stream)
}

async fn receive(stream: &mut Stream) -> ResultType<BytesMut> {
    Ok(stream.next().await.context("connection closed")??)
}

fn verify_server(ex: &KeyExchange, pin: &[u8; 32]) -> ResultType<box_::PublicKey> {
    let key = sign::PublicKey(*pin);
    ensure!(ex.keys.len() == 1, "invalid rendezvous key exchange");
    let pk = sign::verify(&ex.keys[0], &key)
        .ok()
        .and_then(|bytes| box_::PublicKey::from_slice(&bytes))
        .context("invalid rendezvous key signature")?;
    let signed = sign::verify(&ex.signed_params, &key)
        .ok()
        .context("invalid rendezvous parameters signature")?;
    let params = KxParams::parse_from_bytes(
        signed
            .strip_prefix(tcp::KX_PARAMS_DOMAIN)
            .context("invalid rendezvous parameters")?,
    )?;
    ensure!(
        params.pk[..] == pk.0 && params.version == ex.version && ex.version >= 1,
        "invalid rendezvous key or version"
    );
    Ok(pk)
}

async fn rendezvous(settings: &Settings) -> ResultType<Stream> {
    let mut stream = connect(&settings.server).await?;
    let msg = RendezvousMessage::parse_from_bytes(&receive(&mut stream).await?)?;
    let Some(Union::KeyExchange(ex)) = msg.union else {
        bail!("rendezvous server did not offer encryption");
    };
    let server = verify_server(&ex, &settings.key)?;
    let (public, secret) = box_::gen_keypair();
    let key = secretbox::gen_key();
    let sealed = box_::seal(
        &key.0,
        &box_::Nonce([0; box_::NONCEBYTES]),
        &server,
        &secret,
    );
    let picked = tcp::kx_version_for(ex.version);
    let mut reply = RendezvousMessage::new();
    reply.set_key_exchange(KeyExchange {
        keys: vec![Bytes::copy_from_slice(&public.0), sealed.into()],
        version: picked,
        ..Default::default()
    });
    stream.send(&reply).await?;
    stream.set_negotiated_key(
        key,
        true,
        &KxTranscript {
            initiator_pk: &public.0,
            responder_pk: &server.0,
            advertised: ex.version,
            picked,
        },
    )?;
    Ok(stream)
}

async fn register(settings: &Settings) -> ResultType<(Stream, Duration)> {
    let mut stream = rendezvous(settings).await?;
    let mut msg = RendezvousMessage::new();
    msg.set_register_pk(RegisterPk {
        id: settings.id.clone(),
        uuid: Bytes::copy_from_slice(&settings.uuid),
        pk: Bytes::copy_from_slice(&settings.identity.public_key().0),
        ..Default::default()
    });
    stream.send(&msg).await?;
    let reply = RendezvousMessage::parse_from_bytes(&receive(&mut stream).await?)?;
    let Some(Union::RegisterPkResponse(response)) = reply.union else {
        bail!("missing registration response");
    };
    ensure!(
        response.result.enum_value() == Ok(register_pk_response::Result::OK),
        "registration refused ({:?})",
        response.result
    );
    let keep_alive = match response.keep_alive {
        1..=300 => response.keep_alive as u64,
        _ => 60,
    };
    Ok((stream, Duration::from_millis(keep_alive * 1500)))
}

async fn listen(settings: &Arc<Settings>, sessions: &Arc<Semaphore>) -> ResultType<()> {
    let (mut stream, idle) = timeout(CONNECT_TIMEOUT, register(settings)).await??;
    throttled_log!(LOG_INTERVAL, info, "Registered with the rendezvous server");
    loop {
        let bytes = timeout(idle, receive(&mut stream)).await??;
        if bytes.is_empty() {
            // hbbs expects a raw, empty heartbeat that does not advance the cipher.
            stream.send_bytes(Bytes::new()).await?;
            continue;
        }
        let msg = RendezvousMessage::parse_from_bytes(&bytes)?;
        let Some(request) = msg.union else { continue };
        let invitation = match Invitation::new(request, &settings.relay) {
            Ok(Some(invitation)) => invitation,
            Ok(None) => continue,
            Err(err) => {
                throttled_log!(LOG_INTERVAL, warn, "Invalid relay request: {err}");
                continue;
            }
        };
        let Ok(permit) = sessions.clone().try_acquire_owned() else {
            throttled_log!(LOG_INTERVAL, warn, "Session limit reached");
            continue;
        };
        let settings = settings.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(err) = invitation.serve(&settings).await {
                throttled_log!(LOG_INTERVAL, warn, "Relay session ended: {err:#}");
            }
        });
    }
}

struct Invitation {
    socket_addr: Bytes,
    peer: SocketAddr,
    uuid: Option<String>,
    permissions: Option<ControlPermissions>,
}

impl Invitation {
    fn new(request: Union, relay: &str) -> ResultType<Option<Self>> {
        let (socket_addr, uuid, permissions) = match request {
            Union::PunchHole(ph) if ph.webrtc_signaling_ticket.is_empty() => {
                (ph.socket_addr, None, ph.control_permissions)
            }
            Union::FetchLocalAddr(fla) => (fla.socket_addr, None, fla.control_permissions),
            Union::RequestRelay(rr) => {
                ensure!(
                    rr.secure && rr.transport_invitation.is_none(),
                    "unsupported relay mode"
                );
                ensure!(
                    check_port(&rr.relay_server, RELAY_PORT).eq_ignore_ascii_case(relay),
                    "unconfigured relay endpoint"
                );
                ensure!(
                    (1..=128).contains(&rr.uuid.len())
                        && rr
                            .uuid
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                    "invalid relay pairing ID"
                );
                (rr.socket_addr, Some(rr.uuid), rr.control_permissions)
            }
            _ => return Ok(None),
        };
        let peer = decode_peer(&socket_addr)?;
        Ok(Some(Self {
            socket_addr,
            peer,
            uuid,
            permissions: permissions.into_option(),
        }))
    }

    async fn serve(self, settings: &Settings) -> ResultType<()> {
        let mut server = timeout(CONNECT_TIMEOUT, rendezvous(settings)).await??;
        let mut response = RelayResponse {
            socket_addr: self.socket_addr,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            ..Default::default()
        };
        let uuid = match self.uuid {
            Some(uuid) => uuid,
            None => {
                let uuid = Uuid::new_v4().to_string();
                response.uuid = uuid.clone();
                response.relay_server = settings.relay.clone();
                response.set_id(settings.id.clone());
                uuid
            }
        };
        let mut reply = RendezvousMessage::new();
        reply.set_relay_response(response);
        server.send(&reply).await?;
        drop(server);

        let mut peer = timeout(CONNECT_TIMEOUT, connect(&settings.relay)).await??;
        let mut attach = RendezvousMessage::new();
        attach.set_request_relay(RequestRelay {
            licence_key: STANDARD.encode(settings.key),
            uuid,
            ..Default::default()
        });
        peer.send(&attach).await?;
        timeout(CONNECT_TIMEOUT, secure_peer(&mut peer, settings)).await??;
        session::serve(&mut peer, self.peer, self.permissions, settings).await
    }
}

fn decode_peer(bytes: &[u8]) -> ResultType<SocketAddr> {
    if bytes.len() <= 16 {
        // AddrMangle subtracts the embedded timestamp without checking for underflow.
        let mut padded = [0; 16];
        padded[..bytes.len()].copy_from_slice(bytes);
        let n = u128::from_le_bytes(padded);
        let stamp = (n >> 17) & u32::MAX as u128;
        let low = stamp & 0xffff;
        ensure!(
            (stamp..=stamp + u32::MAX as u128).contains(&(n >> 49))
                && (low + 1..=low + 0xffff).contains(&(n & 0x1ffff)),
            "invalid IPv4 peer address"
        );
    } else {
        ensure!(bytes.len() == 18, "invalid IPv6 peer address");
    }
    let peer = try_into_v4(AddrMangle::decode(bytes));
    ensure!(
        !peer.ip().is_unspecified() && peer.port() != 0,
        "invalid peer address"
    );
    Ok(peer)
}

async fn secure_peer(stream: &mut Stream, settings: &Settings) -> ResultType<()> {
    let (public, secret) = box_::gen_keypair();
    let advertised = tcp::KX_VERSION_LATEST;
    let identity = IdPk {
        id: settings.id.clone(),
        pk: Bytes::copy_from_slice(&public.0),
        kx_version: advertised,
        ..Default::default()
    };
    let mut msg = Message::new();
    msg.set_signed_id(SignedId {
        id: sign::sign(&identity.write_to_bytes()?, &settings.identity).into(),
        ..Default::default()
    });
    stream.send(&msg).await?;
    let reply = Message::parse_from_bytes(&receive(stream).await?)?;
    let Some(message::Union::PublicKey(pk)) = reply.union else {
        bail!("controller did not negotiate encryption");
    };
    ensure!(
        (1..=advertised).contains(&pk.kx_version),
        "unsupported peer key version"
    );
    let key = tcp::Encrypt::decode(&pk.symmetric_value, &pk.asymmetric_value, &secret)?;
    stream.set_negotiated_key(
        key,
        false,
        &KxTranscript {
            initiator_pk: &pk.asymmetric_value,
            responder_pk: &public.0,
            advertised,
            picked: pk.kx_version,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendezvous_requires_the_pinned_signature_and_signed_version() {
        hbb_common::sodiumoxide::init().unwrap();
        let (pin, signer) = sign::gen_keypair();
        let mut pk = box_::gen_keypair().0;
        pk.0[31] |= 0x80;
        let mut signed = tcp::KX_PARAMS_DOMAIN.to_vec();
        signed.extend(
            KxParams {
                pk: pk.0.to_vec().into(),
                version: 1,
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap(),
        );
        let mut ex = KeyExchange {
            keys: vec![sign::sign(&pk.0, &signer).into()],
            version: 1,
            signed_params: sign::sign(&signed, &signer).into(),
            ..Default::default()
        };
        assert_eq!(verify_server(&ex, &pin.0).unwrap(), pk);
        let (wrong_pin, _) = sign::gen_keypair();
        assert!(verify_server(&ex, &wrong_pin.0).is_err());
        ex.version = 0;
        assert!(verify_server(&ex, &pin.0).is_err());
        ex.signed_params = Bytes::new();
        assert!(verify_server(&ex, &pin.0).is_err());
    }

    #[test]
    fn relay_requests_require_encryption_and_the_configured_endpoint() {
        let relay = "relay.test:21117";
        let mut request = RequestRelay {
            socket_addr: AddrMangle::encode("127.0.0.1:10001".parse().unwrap()).into(),
            uuid: "pairing-id".into(),
            relay_server: "relay.test".into(),
            secure: true,
            ..Default::default()
        };
        let accepted = |rr| Invitation::new(Union::RequestRelay(rr), relay);
        assert!(accepted(request.clone()).unwrap().is_some());
        request.secure = false;
        assert!(accepted(request.clone()).is_err());
        request.secure = true;
        request.relay_server = "other.test:21117".into();
        assert!(accepted(request.clone()).is_err());
        request.relay_server = relay.into();
        request.socket_addr = Bytes::from_static(&[0, 0, 2]);
        assert!(accepted(request).is_err());
    }
}
