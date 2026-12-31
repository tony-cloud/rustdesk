use super::*;
use hbb_common::{sodiumoxide::crypto::secretbox::Key, tcp::FramedStream};
use std::time::Duration;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

async fn pair() -> (Stream, Stream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).await.unwrap();
    let (host, _) = listener.accept().await.unwrap();
    let wrap = |tcp: TcpStream| {
        tcp.set_nodelay(true).unwrap();
        let mut stream = Stream::from(tcp, addr);
        stream.set_key(Key([7; 32]));
        stream
    };
    (wrap(client), wrap(host))
}

#[tokio::test]
async fn refuses_plaintext_and_wrapped_tcp_variants() {
    let (socket, _) = duplex(64);
    let mut wrapped = Stream::Tcp(FramedStream::from(socket, "127.0.0.1:0".parse().unwrap()));
    wrapped.set_key(Key([7; 32]));
    assert!(prepare(&mut wrapped).is_err());
    let (mut client, _) = pair().await;
    if let Stream::Tcp(tcp) = &mut client {
        tcp.2 = None;
    }
    assert!(prepare(&mut client).is_err());
}

#[tokio::test]
async fn preserves_login_counters_and_distinguishes_keepalives_from_usb_bytes() {
    let (mut client, mut peer) = pair().await;
    client.send_raw(vec![1, 2]).await.unwrap();
    peer.next().await.unwrap().unwrap();
    peer.send_raw(vec![3, 4]).await.unwrap();
    client.next().await.unwrap().unwrap();
    let mut usb = owned(client, ()).unwrap();
    timeout(Duration::from_secs(3), async {
        peer.send_bytes(Bytes::from_static(&[0])).await.unwrap();
        peer.send_raw(vec![5]).await.unwrap();
        assert_eq!(usb.read_u8().await.unwrap(), 5);
        usb.write_all(&[6]).await.unwrap();
        assert_eq!(&peer.next().await.unwrap().unwrap()[..], &[6]);
        usb.shutdown().await.unwrap();
        assert!(peer.next().await.is_none());
        peer.send_raw(vec![7]).await.unwrap();
        assert_eq!(usb.read_u8().await.unwrap(), 7);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shutdown_delivers_the_last_reply_before_drop() {
    for borrowed_socket in [false, true] {
        let (mut client, mut peer) = pair().await;
        let mut usb = if borrowed_socket {
            let (usb, bridge, revoked) = borrowed();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = revoked => (),
                    result = drive(&mut client, bridge) => result.unwrap(),
                }
            });
            usb
        } else {
            owned(client, ()).unwrap()
        };
        timeout(Duration::from_secs(3), async {
            usb.write_all(b"final reply").await.unwrap();
            usb.shutdown().await.unwrap();
            usb.shutdown().await.unwrap();
            drop(usb);
            assert_eq!(&peer.next().await.unwrap().unwrap()[..], b"final reply");
            assert!(peer.next().await.is_none());
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn dropping_a_backpressured_tunnel_releases_the_relay_guard() {
    let (client, mut peer) = pair().await;
    let (guard, released) = oneshot::channel::<()>();
    let mut usb = owned(client, guard).unwrap();
    timeout(Duration::from_secs(3), async {
        for _ in 0..=CAPACITY / CHUNK {
            peer.send_raw(vec![1; CHUNK]).await.unwrap();
        }
        usb.write_all(&[9]).await.unwrap();
        assert_eq!(&peer.next().await.unwrap().unwrap()[..], &[9]);
        drop(usb);
        assert!(released.await.is_err());
    })
    .await
    .unwrap();
}
