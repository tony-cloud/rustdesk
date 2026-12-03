//! A loopback-only transport for testing QUIC connection migration.

use std::{
    error::Error,
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use quinn::{
    congestion::CubicConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    rustls::{
        self,
        pki_types::{CertificateDer, PrivateKeyDer},
        RootCertStore,
    },
    ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig, StreamId,
    TransportConfig, VarInt,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const ALPN: &[u8] = b"rustdesk-quic-prototype/1";
const WINDOW_BYTES: u32 = 64 * 1024;

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Owns the endpoint for one client connection, including its UDP socket.
pub struct Client {
    endpoint: Endpoint,
    connection: ConnectionControl,
}

impl Client {
    /// Use the supplied trust anchor and verify `server_name` in the server certificate.
    /// Call this from an active Tokio runtime.
    pub async fn connect(
        address: SocketAddr,
        server_name: &str,
        trust_anchor: CertificateDer<'static>,
    ) -> Result<(Self, QuicDuplex)> {
        if address.ip() != Ipv4Addr::LOCALHOST {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "IPv4 loopback required").into(),
            );
        }

        let mut roots = RootCertStore::empty();
        roots.add(trust_anchor)?;
        let mut tls = rustls::ClientConfig::builder_with_provider(ring_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.enable_early_data = false;
        let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        config.transport_config(transport_config(0));

        let endpoint = Endpoint::client(loopback())?;
        let connection = endpoint.connect_with(config, address, server_name)?.await?;
        let (send, recv) = connection.open_bi().await?;
        Ok((
            Self {
                endpoint,
                connection: ConnectionControl(connection),
            },
            QuicDuplex { send, recv },
        ))
    }

    pub fn control(&self) -> &ConnectionControl {
        &self.connection
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Move this endpoint to a freshly bound loopback UDP port without replacing the stream.
    pub fn rebind(&self) -> io::Result<SocketAddr> {
        let socket = UdpSocket::bind(loopback())?;
        let address = socket.local_addr()?;
        self.endpoint.rebind(socket)?;
        Ok(address)
    }
}

pub struct Listener {
    endpoint: Endpoint,
}

impl Listener {
    /// Listen on an ephemeral IPv4 loopback port in the current Tokio runtime.
    pub fn bind(
        certificate_chain: Vec<CertificateDer<'static>>,
        private_key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        let mut tls = rustls::ServerConfig::builder_with_provider(ring_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(certificate_chain, private_key)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.max_early_data_size = 0;
        let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        config.transport_config(transport_config(1));
        config.migration(true);
        Ok(Self {
            endpoint: Endpoint::server(config, loopback())?,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Quinn makes the stream visible to the listener once the client sends bytes.
    pub async fn accept(&self) -> Result<Option<(ConnectionControl, QuicDuplex)>> {
        let Some(incoming) = self.endpoint.accept().await else {
            return Ok(None);
        };
        let connection = incoming.await?;
        // Keep the advertised first stream without granting replacement credit.
        connection.set_max_concurrent_bi_streams(VarInt::from_u32(0));
        let (send, recv) = connection.accept_bi().await?;
        Ok(Some((
            ConnectionControl(connection),
            QuicDuplex { send, recv },
        )))
    }
}

/// The session owner can hold this handle while stream I/O is pending elsewhere.
#[derive(Clone)]
pub struct ConnectionControl(Connection);

impl ConnectionControl {
    pub fn stable_id(&self) -> usize {
        self.0.stable_id()
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.0.remote_address()
    }

    /// Abort the connection and wake pending local reads and writes.
    /// Buffered data might be lost. Use stream shutdown for an orderly send close.
    pub fn close(&self) {
        self.0.close(VarInt::from_u32(0), b"closed");
    }
}

/// An ordered reliable stream with Quinn flow control and no additional byte queue.
/// Tokio's single `write` is cancellation safe. An interrupted `write_all` can
/// leave a prefix on the stream, so keep a write cursor or close the connection.
pub struct QuicDuplex {
    send: SendStream,
    recv: RecvStream,
}

impl QuicDuplex {
    pub fn id(&self) -> StreamId {
        self.send.id()
    }
}

impl AsyncRead for QuicDuplex {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for QuicDuplex {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn transport_config(incoming_bidi_streams: u32) -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_bidi_streams(VarInt::from_u32(incoming_bidi_streams))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .stream_receive_window(VarInt::from_u32(WINDOW_BYTES))
        .receive_window(VarInt::from_u32(WINDOW_BYTES))
        .send_window(u64::from(WINDOW_BYTES))
        .datagram_receive_buffer_size(None)
        .datagram_send_buffer_size(0)
        .congestion_controller_factory(Arc::new(CubicConfig::default()));
    Arc::new(config)
}

#[cfg(test)]
mod tests;
