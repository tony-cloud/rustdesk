//! Dedicated, already authenticated TCP connections only. The TCP constructors
//! set NODELAY before hbb_common erases the socket type. Its public API cannot
//! query that option afterwards, so callers accepting sockets must set it too.

use hbb_common::{
    bytes::Bytes,
    futures::{SinkExt, StreamExt},
    sodiumoxide::crypto::secretbox::MACBYTES,
    tokio_util::task::AbortOnDropHandle,
    Stream,
};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{ready, Context, Poll},
};
use tokio::{
    io::{duplex, split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf},
    sync::oneshot,
};

const CHUNK: usize = 64 * 1024;
pub const CAPACITY: usize = 4 * CHUNK;

pub fn eligible(stream: &Stream) -> bool {
    // KCP and proxied streams also use Stream::Tcp. Only a concrete Tokio
    // TcpStream exposes a connected address through TcpStreamTrait.
    matches!(stream, Stream::Tcp(tcp)
        if tcp.is_secured() && tcp.get_ref().0.as_ref().tcp_peer_addr().is_some())
}

pub fn prepare(stream: &mut Stream) -> io::Result<()> {
    if !eligible(stream) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "USB sharing requires an encrypted TCP connection",
        ));
    }
    stream.set_max_packet_length(CHUNK + MACBYTES);
    Ok(())
}

/// Keep the shutdown acknowledgement with the duplex endpoint so a borrowed
/// connection cannot report success before the encrypted sink closes.
pub struct Bridge(DuplexStream, oneshot::Sender<()>);

/// Terminal handoff. Drop the connection on return or cancellation. A partially
/// sent record cannot be retried and the split receive counter lives in this pump.
pub async fn drive(stream: &mut Stream, Bridge(mut local, drained): Bridge) -> io::Result<()> {
    prepare(stream)?;
    pump(stream, &mut local, drained).await
}

async fn pump(
    stream: &mut Stream,
    local: &mut DuplexStream,
    drained: oneshot::Sender<()>,
) -> io::Result<()> {
    let Stream::Tcp(tcp) = stream else {
        return Err(io::ErrorKind::Unsupported.into());
    };
    // send_raw and next both require exclusive access to the entire stream.
    // Split the original codec, preserving buffered login bytes and both
    // negotiated cipher counters, so TCP backpressure cannot block reads.
    let tx = tcp.2.as_mut().ok_or(io::ErrorKind::PermissionDenied)?;
    let mut rx = tx.clone();
    let (mut sink, mut source) = (&mut tcp.0).split();
    let (mut reader, mut writer) = split(local);
    let outbound = async {
        let mut buf = vec![0; CHUNK];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                sink.close().await?;
                let _ = drained.send(());
                return Ok(());
            }
            sink.send(Bytes::from(tx.enc(&buf[..n]))).await?;
        }
    };
    let inbound = async {
        while let Some(record) = source.next().await {
            let mut bytes = record?;
            // hbb_common passes plaintext keepalives through its decryptor.
            // Check ciphertext length so encrypted single bytes remain valid.
            if bytes.len() <= 1 {
                continue;
            }
            rx.dec(&mut bytes)?;
            writer.write_all(&bytes).await?;
        }
        writer.shutdown().await
    };
    tokio::try_join!(inbound, outbound)?;
    Ok(())
}

pub fn owned(mut stream: Stream, guard: impl Send + 'static) -> io::Result<crate::BoxStream> {
    prepare(&mut stream)?;
    let (io, mut local) = duplex(CAPACITY);
    let (drained, shutdown) = oneshot::channel();
    let failure = Arc::new(OnceLock::new());
    let report = Arc::clone(&failure);
    let task = tokio::spawn(async move {
        let _guard = guard;
        if let Err(error) = pump(&mut stream, &mut local, drained).await {
            report.get_or_init(|| error);
        }
    });
    Ok(Box::new(Connection {
        io,
        shutdown: Some(shutdown),
        _guard: AbortOnDropHandle::new(task),
        failure: Some(failure),
    }))
}

/// Select the cancellation future against both login and drive. Waiting for
/// duplex EOF alone would strand the socket if the peer stopped reading.
pub fn borrowed() -> (
    crate::BoxStream,
    Bridge,
    impl Future<Output = ()> + Send + 'static,
) {
    let (io, local) = duplex(CAPACITY);
    let (drained, shutdown) = oneshot::channel();
    let (guard, closed) = oneshot::channel::<()>();
    let stream = Connection {
        io,
        shutdown: Some(shutdown),
        _guard: guard,
        failure: None,
    };
    (Box::new(stream), Bridge(local, drained), async move {
        let _ = closed.await;
    })
}

struct Connection<G> {
    io: DuplexStream,
    shutdown: Option<oneshot::Receiver<()>>,
    _guard: G,
    failure: Option<Arc<OnceLock<io::Error>>>,
}

impl<G: Unpin> AsyncRead for Connection<G> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.io).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() == before {
            if let Some(error) = self.failure.as_ref().and_then(|failure| failure.get()) {
                return Poll::Ready(Err(io::Error::new(error.kind(), error.to_string())));
            }
        }
        result
    }
}

impl<G: Unpin> AsyncWrite for Connection<G> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(Pin::new(&mut self.io).poll_shutdown(cx))?;
        if let Some(done) = &mut self.shutdown {
            if done.is_terminated() || ready!(Pin::new(done).poll(cx)).is_err() {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            self.shutdown = None;
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests;
