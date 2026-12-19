use crate::{
    client::Interface,
    kcp_stream::KcpStream,
    port_forward_mux::{Tunnel, UdpMapping, MAX_CHANNELS, MAX_DATAGRAM},
};
use base::message_proto::PeerInfo;
use hbb_common::{
    anyhow::Context,
    bail,
    bytes::Bytes,
    futures::{stream::FuturesUnordered, StreamExt},
    tokio::{
        self,
        net::{TcpListener, UdpSocket},
    },
    ResultType, Stream,
};
use std::{net::Ipv4Addr, num::NonZeroU16, sync::Arc};

pub(super) struct Rules {
    pub(super) transport: String,
    pub(super) mappings: Vec<Mapping>,
}

pub(super) struct Mapping {
    pub(super) udp: bool,
    pub(super) local: u16,
    pub(super) host: String,
    pub(super) port: i32,
}

pub(super) fn parse(args: &[String]) -> ResultType<Rules> {
    let (transport, args) = match args {
        [flag, value, rest @ ..] if flag == "--transport" => {
            if !matches!(value.as_str(), "auto" | "tcp" | "udp") {
                bail!("Expected --transport auto, tcp or udp");
            }
            (value.clone(), rest)
        }
        _ => (String::new(), args),
    };
    if args.is_empty() || args.len() % 3 != 0 {
        bail!("Specify a local port, remote host and remote port for each forward");
    }
    if args.len() / 3 > MAX_CHANNELS {
        bail!("At most {MAX_CHANNELS} forwards are supported");
    }
    let mut mappings = Vec::new();
    for target in args.chunks_exact(3) {
        let (local, udp) = match target[0].split_once('/') {
            None => (target[0].as_str(), false),
            Some((port, "tcp")) => (port, false),
            Some((port, "udp")) => (port, true),
            _ => bail!("Expected /tcp or /udp after the local port"),
        };
        let local = local
            .parse::<NonZeroU16>()
            .context("Invalid local port")?
            .get();
        if mappings
            .iter()
            .any(|m: &Mapping| m.local == local && m.udp == udp)
        {
            bail!("Local port {local} was specified twice");
        }
        let host = &target[1];
        if host.is_empty() || host.contains(char::is_whitespace) || host.contains(char::is_control)
        {
            bail!("Invalid remote host");
        }
        let port = target[2]
            .parse::<NonZeroU16>()
            .context("Invalid remote port")?
            .get();
        mappings.push(Mapping {
            local,
            udp,
            host: host.clone(),
            port: i32::from(port),
        });
    }
    if (mappings.len() > 1 || mappings[0].udp)
        && mappings
            .iter()
            .any(|m| !base::port_forward::valid_host(&m.host))
    {
        bail!("Invalid remote host");
    }
    Ok(Rules {
        transport,
        mappings,
    })
}

enum Listener {
    Tcp(TcpListener),
    Udp(Arc<UdpSocket>),
}

pub(super) async fn run(
    peer: Stream,
    kcp: Option<KcpStream>,
    info: &PeerInfo,
    rules: Rules,
    interface: impl Interface,
) -> ResultType<()> {
    if !peer.is_secured() {
        bail!("Port forwarding requires an encrypted connection");
    }
    let features = info.features.as_ref();
    if !features.is_some_and(|f| f.port_forward_mux) {
        bail!("The host does not support multiplexed port forwarding");
    }
    let mappings = rules.mappings;
    let udp = mappings.iter().any(|m| m.udp);
    if udp && !features.is_some_and(|f| f.port_forward_udp) {
        bail!("The host does not support UDP forwarding");
    }
    if (udp || mappings.len() > 1) && !features.is_some_and(|f| f.port_forward_multi_target) {
        bail!("The host supports only one forwarding target per connection");
    }

    let mut listeners = Vec::new();
    for mapping in mappings {
        let addr = (Ipv4Addr::LOCALHOST, mapping.local);
        let listener = if mapping.udp {
            UdpSocket::bind(addr)
                .await
                .map(|s| Listener::Udp(Arc::new(s)))
        } else {
            TcpListener::bind(addr).await.map(Listener::Tcp)
        }
        .with_context(|| format!("Cannot listen on 127.0.0.1:{}", mapping.local))?;
        listeners.push((listener, mapping));
    }
    let tunnel = Tunnel::new();
    let handle = if udp {
        tunnel.set_muxed_udp(peer, kcp, interface)
    } else {
        tunnel.set_muxed(peer, kcp, interface)
    };
    let mut accepts = FuturesUnordered::new();
    for (listener, mapping) in listeners {
        eprintln!(
            "127.0.0.1:{}{} -> {}:{}",
            mapping.local,
            if mapping.udp { "/udp" } else { "" },
            mapping.host,
            mapping.port
        );
        let handle = handle.clone();
        accepts.push(async move {
            let listener = match listener {
                Listener::Tcp(listener) => listener,
                Listener::Udp(socket) => {
                    let mut sources = UdpMapping::new();
                    let mut buf = vec![0; MAX_DATAGRAM];
                    loop {
                        let (len, from) = match socket.recv_from(&mut buf).await {
                            Ok(packet) => packet,
                            Err(err) => return err,
                        };
                        if let Err(err) = sources.forward(
                            &handle,
                            &socket,
                            from,
                            &mapping.host,
                            mapping.port,
                            Bytes::copy_from_slice(&buf[..len]),
                            None,
                        ) {
                            hbb_common::log::trace!("Dropped forwarded UDP datagram: {err}");
                        }
                    }
                }
            };
            loop {
                match listener.accept().await {
                    Ok((socket, _)) => {
                        if let Err(err) =
                            handle.open(&mapping.host, mapping.port, socket, Vec::new())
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
        let err = run(peer, None, &info, parse(&args).unwrap(), cli)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("only one forwarding target"));
    }

    #[test]
    fn accepts_multiple_explicit_targets() {
        let args = ["8080", "localhost", "80", "8443", "::1", "443"].map(String::from);
        let mappings = parse(&args).unwrap().mappings;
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
            "80 localhost 80 80/tcp localhost 81",
            "80/udp localhost 80 80/udp localhost 81",
            "80/quic localhost 80",
            "--transport unknown 80 localhost 80",
        ] {
            let args = args
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>();
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }
}
