use base::message_proto::{message, misc, usb_bootstrap::Kind, Message, PublicKey, UsbBootstrap};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::CONNECT_TIMEOUT,
    protobuf::Message as _,
    rendezvous_proto::IdPk,
    sodiumoxide::crypto::{box_, secretbox, sign},
    tcp::{self, FramedStream},
    ResultType, Stream,
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tcdesk_usb::{transport, BoxStream, Dial, Grant};
use tokio::time::timeout;

pub struct Host {
    endpoint: SocketAddr,
    pub id: String,
    pin: sign::PublicKey,
}

fn local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.segments()[0] & 0xfe00 == 0xfc00
                || ip.segments()[0] & 0xffc0 == 0xfe80
                || ip.to_ipv4_mapped().is_some_and(|ip| local(ip.into()))
        }
    }
}

pub async fn read(stream: &mut Stream) -> ResultType<Message> {
    let bytes = stream.next().await.context("Connection closed")??;
    Ok(Message::parse_from_bytes(&bytes)?)
}

impl Host {
    pub fn new(endpoint: SocketAddr, id: String, key: &str) -> ResultType<Self> {
        ensure!(
            endpoint.port() != 0 && local(endpoint.ip()),
            "Invalid LAN endpoint"
        );
        ensure!(
            !id.is_empty()
                && id.len() <= 253
                && id
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.')),
            "Invalid LAN identity"
        );
        let pin = sign::PublicKey::from_slice(&STANDARD.decode(key)?).context("Invalid LAN pin")?;
        Ok(Self { endpoint, id, pin })
    }

    // Repeat the signed exchange and encrypted confirmation on every TCP socket.
    pub async fn connect(&self) -> ResultType<Stream> {
        let mut stream =
            Stream::Tcp(FramedStream::new(self.endpoint, None, CONNECT_TIMEOUT).await?);
        stream.set_max_packet_length(4096);
        let hello = read(&mut stream).await?;
        let Some(message::Union::PublicKey(key)) = hello.union.as_ref() else {
            bail!("Expected a LAN host key");
        };
        ensure!(
            key.asymmetric_value.as_ref() == self.pin.0.as_slice()
                && key.symmetric_value.is_empty()
                && key.kx_version == 0,
            "LAN pin mismatch"
        );
        let Some(message::Union::SignedId(signed)) = read(&mut stream).await?.union else {
            bail!("Missing LAN identity");
        };
        let identity = IdPk::parse_from_bytes(
            &sign::verify(&signed.id, &self.pin)
                .map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied))?,
        )?;
        let ephemeral =
            box_::PublicKey::from_slice(&identity.pk).context("Invalid ephemeral key")?;
        let advertised = identity.kx_version;
        let picked = tcp::kx_version_for(advertised);
        ensure!(
            identity.id == self.id && identity.dtls_fingerprint.is_empty() && picked == 1,
            "Unexpected LAN identity or key exchange"
        );
        let (public, private) = box_::gen_keypair();
        let secret = secretbox::gen_key();
        let nonce = box_::Nonce([0; box_::NONCEBYTES]);
        let mut reply = Message::new();
        reply.set_public_key(PublicKey {
            asymmetric_value: public.0.to_vec().into(),
            symmetric_value: box_::seal(&secret.0, &nonce, &ephemeral, &private).into(),
            kx_version: picked,
            ..Default::default()
        });
        stream.send(&reply).await?;
        stream.set_negotiated_key(
            secret,
            true,
            &tcp::KxTranscript {
                initiator_pk: &public.0,
                responder_pk: &ephemeral.0,
                advertised,
                picked,
            },
        )?;
        ensure!(
            transport::eligible(&stream) && read(&mut stream).await? == hello,
            "Missing encrypted LAN confirmation"
        );
        stream.set_max_packet_length(usize::MAX);
        Ok(stream)
    }

    async fn redeem(&self, grant: Grant) -> ResultType<BoxStream> {
        let mut peer = self.connect().await?;
        transport::prepare(&mut peer)?;
        ensure!(
            usb_record(&mut peer).await?.has_hash(),
            "Expected USB challenge"
        );
        let mut request = Message::new();
        request.set_usb_bootstrap(UsbBootstrap {
            kind: Kind::Redeem.into(),
            version: 1,
            role: grant.role(),
            device: grant.device_id,
            generation: grant.generation,
            direction: grant.direction(),
            ticket: grant.ticket.to_vec().into(),
            peer_id: grant.peer_id,
            ..Default::default()
        });
        peer.send(&request).await?;
        let mut expected = request.take_usb_bootstrap();
        expected.kind = Kind::Ready.into();
        expected.ticket.clear();
        for _ in 0..32 {
            match usb_record(&mut peer).await?.union {
                Some(message::Union::Misc(m))
                    if matches!(m.union, Some(misc::Union::PermissionInfo(_))) => {}
                Some(message::Union::TestDelay(t)) if !t.from_client => {}
                Some(message::Union::UsbBootstrap(reply)) if reply == expected => {
                    return Ok(transport::owned(peer, ())?);
                }
                _ => bail!("Unexpected USB handshake reply"),
            }
        }
        bail!("Too many USB handshake records")
    }
}

async fn usb_record(stream: &mut Stream) -> ResultType<Message> {
    let bytes = stream.next().await.context("USB connection closed")??;
    ensure!(
        (2..=8192).contains(&bytes.len()),
        "Invalid USB handshake size"
    );
    Ok(Message::parse_from_bytes(&bytes)?)
}

#[async_trait::async_trait]
impl Dial for Host {
    async fn open(&self, grant: Grant) -> io::Result<BoxStream> {
        timeout(Duration::from_secs(10), self.redeem(grant))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(|_| io::Error::other("USB stream authentication failed"))
    }
}
