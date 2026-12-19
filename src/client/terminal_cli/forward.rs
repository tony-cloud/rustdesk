use crate::{
    client::Interface,
    port_forward_mux::{Tunnel, MAX_CHANNELS},
};
use base::message_proto::PeerInfo;
use hbb_common::{
    anyhow::Context,
    bail,
    futures::{stream::FuturesUnordered, StreamExt},
    tokio::{self, net::TcpListener},
    ResultType, Stream,
};
use std::{net::Ipv4Addr, num::NonZeroU16};

pub(super) struct Mapping {
    pub(super) local: u16,
    pub(super) host: String,
    pub(super) port: i32,
}

pub(super) fn parse(args: &[String]) -> ResultType<Vec<Mapping>> {
    if args.is_empty() || args.len() % 3 != 0 {
        bail!("Specify a local port, remote host and remote port for each forward");
    }
    if args.len() / 3 > MAX_CHANNELS {
        bail!("At most {MAX_CHANNELS} forwards are supported");
    }
    let mut mappings = Vec::new();
    for target in args.chunks_exact(3) {
        let local = target[0]
            .parse::<NonZeroU16>()
            .context("Invalid local port")?
            .get();
        if mappings.iter().any(|m: &Mapping| m.local == local) {
            bail!("Local port {local} was specified twice");
        }
        let host = &target[1];
        if host.is_empty() || host.contains(char::is_whitespace) || host.contains(char::is_control) {
            bail!("Invalid remote host");
        }
        let port = target[2]
            .parse::<NonZeroU16>()
            .context("Invalid remote port")?
            .get();
        mappings.push(Mapping {
            local,
            host: host.clone(),
            port: i32::from(port),
        });
    }
    Ok(mappings)
}

pub(super) async fn run(
    peer: Stream,
    info: &PeerInfo,
    mappings: Vec<Mapping>,
    interface: impl Interface,
) -> ResultType<()> {
    if !peer.is_secured() {
        bail!("Port forwarding requires an encrypted connection");
    }
    let features = info.features.as_ref();
    if !features.is_some_and(|f| f.port_forward_mux) {
        bail!("The host does not support multiplexed port forwarding");
    }
    if mappings.len() > 1 && !features.is_some_and(|f| f.port_forward_multi_target) {
        bail!("The host supports only one forwarding target per connection");
    }

    let mut listeners = Vec::new();
    for mapping in mappings {
        let addr = (Ipv4Addr::LOCALHOST, mapping.local);
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("Cannot listen on 127.0.0.1:{}", mapping.local))?;
        listeners.push((listener, mapping));
    }
    let tunnel = Tunnel::new();
    let handle = tunnel.set_muxed(peer, None, interface);
    let mut accepts = FuturesUnordered::new();
    for (listener, mapping) in listeners {
        eprintln!(
            "127.0.0.1:{} -> {}:{}",
            mapping.local, mapping.host, mapping.port
        );
        let handle = handle.clone();
        accepts.push(async move {
            loop {
                match listener.accept().await {
                    Ok((socket, _)) => {
                        if let Err(err) = handle.open(&mapping.host, mapping.port, socket, Vec::new())
                        {
                            eprintln!("Cannot forward local port {}: {err}", mapping.local);
                        }
                    }
                    Err(err) => break err,
                }
            }
        });
    }
    tokio::select! {
        _ = handle.closed() => bail!("Port forwarding connection lost"),
        Some(err) = accepts.next() => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refuses_multiple_targets_on_a_single_target_host() {
        use base::message_proto::Features;
        use hbb_common::{sodiumoxide::crypto::secretbox, tcp::FramedStream};

        let args = ["8080", "localhost", "80", "8443", "localhost", "443"].map(String::from);
        let (socket, _host) = tokio::io::duplex(4096);
        let mut peer = Stream::Tcp(FramedStream::from(socket, "127.0.0.1:1".parse().unwrap()));
        peer.set_key(secretbox::gen_key());
        let mut info = PeerInfo::new();
        info.features = Some(Features {
            port_forward_mux: true,
            ..Default::default()
        })
        .into();
        let cli = super::super::Cli(Default::default());
        let err = run(peer, &info, parse(&args).unwrap(), cli).await.unwrap_err();
        assert!(err.to_string().contains("only one forwarding target"));
    }

    #[test]
    fn accepts_multiple_explicit_targets() {
        let args = ["8080", "localhost", "80", "8443", "::1", "443"].map(String::from);
        let mappings = parse(&args).unwrap();
        assert_eq!(mappings.len(), 2);
        assert_eq!(mappings[0].local, 8080);
        assert_eq!(mappings[1].host, "::1");
        assert_eq!(mappings[1].port, 443);
    }

    #[test]
    fn rejects_missing_invalid_or_conflicting_ports() {
        for args in [
            "",
            "80 localhost",
            "0 localhost 80",
            "80 localhost 0",
            "80 localhost 65536",
            "0.0.0.0:80 localhost 80",
            "80 localhost 80 80 localhost 81",
        ] {
            let args = args.split_whitespace().map(String::from).collect::<Vec<_>>();
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }
}
