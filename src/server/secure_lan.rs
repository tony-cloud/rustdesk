use super::{create_tcp_connection, ConnectionMeta, ServerPtr};
use base::{
    config::keys::{OPTION_DIRECT_SERVER, OPTION_SECURE_DIRECT_ACCESS_PORT},
    message_proto::{message, Message, PublicKey, SignedId},
};
use hbb_common::{
    anyhow::{ensure, Context},
    config::{self, Config, CONNECT_TIMEOUT},
    log,
    protobuf::Message as _,
    rendezvous_proto::IdPk,
    sodiumoxide::{
        crypto::{box_, sign},
        utils::memzero,
    },
    tcp, timeout, tokio, ResultType, Stream,
};
use std::time::Duration;

const LOG_INTERVAL: Duration = Duration::from_secs(60);

fn port(value: &str, legacy: u16, direct: &str, stopped: bool) -> Option<u16> {
    let port = value.parse::<u16>().ok()?;
    (port != 0 && port != legacy && matches!(direct, "" | "Y") && !stopped).then_some(port)
}

fn configured_port() -> Option<u16> {
    let value = Config::get_option(OPTION_SECURE_DIRECT_ACCESS_PORT);
    if value.is_empty() {
        return None;
    }
    let direct = Config::get_option(OPTION_DIRECT_SERVER);
    // An enforced empty value disables direct connections, unlike an absent setting.
    if direct.is_empty()
        && config::OVERWRITE_SETTINGS
            .read()
            .unwrap()
            .contains_key(OPTION_DIRECT_SERVER)
    {
        return None;
    }
    port(
        &value,
        crate::rendezvous_mediator::get_direct_port() as u16,
        &direct,
        Config::get_bool_option("stop-service") || config::is_outgoing_only(),
    )
}

pub(crate) async fn run(server: ServerPtr) {
    use crate::client::secure_lan::is_lan_ip;

    loop {
        let Some(port) = configured_port() else {
            hbb_common::sleep(1.).await;
            continue;
        };
        let listener = match tcp::listen_any(port).await {
            Ok(listener) => listener,
            Err(error) => {
                hbb_common::throttled_log!(
                    LOG_INTERVAL, warn,
                    "Cannot listen for encrypted LAN connections on port {port}: {error}"
                );
                hbb_common::sleep(1.).await;
                continue;
            }
        };
        while configured_port() == Some(port) {
            let (stream, addr) = match timeout(1000, listener.accept()).await {
                Ok(Ok(pair)) => pair,
                Err(_) => continue,
                Ok(Err(error)) => {
                    hbb_common::throttled_log!(
                        LOG_INTERVAL, warn, "Encrypted LAN accept failed: {error}"
                    );
                    hbb_common::sleep(0.1).await;
                    continue;
                }
            };
            let Ok(local) = stream.local_addr() else {
                continue;
            };
            if !is_lan_ip(addr.ip()) || !is_lan_ip(local.ip()) || configured_port() != Some(port) {
                continue;
            }
            if let Err(error) = stream.set_nodelay(true) {
                log::trace!("Cannot set TCP_NODELAY for encrypted LAN: {error}");
            }
            let server = server.clone();
            tokio::spawn(async move {
                let meta = ConnectionMeta {
                    secure_lan: true,
                    ..Default::default()
                };
                if let Err(error) =
                    create_tcp_connection(server, Stream::from(stream, local), addr, true, meta)
                        .await
                {
                    log::trace!("Encrypted LAN connection failed: {error}");
                }
            });
        }
    }
}

// Only the dedicated listener announces the host key. The signed identity that follows
// proves possession and binds the ephemeral key to the fingerprint the controller pins.
pub(crate) async fn secure_lan_handshake(
    stream: &mut Stream,
    id: &str,
    (mut secret, public): (Vec<u8>, Vec<u8>),
) -> ResultType<()> {
    let seed = secret
        .get(..sign::SEEDBYTES)
        .and_then(sign::Seed::from_slice);
    let (pk, sk) = sign::keypair_from_seed(&seed.context("Missing LAN signing key")?);
    let valid = sk.0.as_slice() == secret && pk.0.as_slice() == public;
    memzero(&mut secret);
    ensure!(
        valid && !id.is_empty() && id.len() <= 256,
        "Invalid LAN host identity"
    );
    let (ephemeral, private) = box_::gen_keypair();
    let advertised = tcp::KX_VERSION_LATEST;
    let identity = IdPk {
        id: id.to_owned(),
        pk: ephemeral.0.to_vec().into(),
        kx_version: advertised,
        ..Default::default()
    };
    let mut hello = Message::new();
    hello.set_public_key(PublicKey {
        asymmetric_value: public.into(),
        ..Default::default()
    });
    let mut signed = Message::new();
    signed.set_signed_id(SignedId {
        id: sign::sign(&identity.write_to_bytes()?, &sk).into(),
        ..Default::default()
    });
    let bytes = timeout(CONNECT_TIMEOUT, async {
        stream.send(&hello).await?;
        stream.send(&signed).await?;
        stream
            .next()
            .await
            .context("Missing encrypted LAN key response")?
            .context("Cannot read encrypted LAN key response")
    })
    .await??;
    let Some(message::Union::PublicKey(reply)) = Message::parse_from_bytes(&bytes)?.union else {
        hbb_common::bail!("Expected an encrypted LAN key response");
    };
    ensure!(
        reply.kx_version == advertised,
        "Unsupported encrypted LAN key exchange"
    );
    let key = tcp::Encrypt::decode(&reply.symmetric_value, &reply.asymmetric_value, &private)?;
    stream.set_negotiated_key(
        key,
        false,
        &tcp::KxTranscript {
            initiator_pk: &reply.asymmetric_value,
            responder_pk: &ephemeral.0,
            advertised,
            picked: reply.kx_version,
        },
    )?;
    ensure!(
        stream.is_secured(),
        "Encrypted LAN connection is not secured"
    );
    // The controller verifies a nonempty encrypted frame before offering to pin our key.
    timeout(CONNECT_TIMEOUT, stream.send(&hello)).await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_lan_requires_a_distinct_opt_in_port_and_enabled_service() {
        for invalid in ["", "0", "bad", "65536", "21118"] {
            assert_eq!(port(invalid, 21118, "Y", false), None);
        }
        assert_eq!(port("21120", 21118, "", false), Some(21120));
        assert_eq!(port("21120", 21118, "Y", false), Some(21120));
        assert_eq!(port("21120", 21118, "N", false), None);
        assert_eq!(port("21120", 21118, "Y", true), None);
    }

    #[tokio::test]
    async fn secure_lan_rejects_missing_or_invalid_key_replies() {
        let (public, secret) = sign::gen_keypair();
        let listener = tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut empty_key = Message::new();
        empty_key.set_public_key(PublicKey {
            kx_version: tcp::KX_VERSION_LATEST,
            ..Default::default()
        });
        let mut legacy = Message::new();
        legacy.set_public_key(PublicKey::new());
        for reply in [None, Some(Message::new()), Some(empty_key), Some(legacy)] {
            let client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut client = Stream::from(client, addr);
            let mut host = Stream::from(listener.accept().await.unwrap().0, addr);
            let (result, ()) = tokio::join!(
                secure_lan_handshake(&mut host, "123456789", (secret.0.to_vec(), public.0.to_vec())),
                async move {
                    for _ in 0..2 {
                        client.next_timeout(3000).await.unwrap().unwrap();
                    }
                    if let Some(reply) = reply {
                        client.send(&reply).await.unwrap();
                    }
                }
            );
            assert!(result.is_err());
            assert!(!host.is_secured());
        }
    }
}
