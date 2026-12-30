use super::*;
use crate::transport;
use hbb_common::{sodiumoxide::crypto::secretbox::Key, Stream};
use tokio::{
    io::{duplex, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
    time::{advance, timeout},
};

fn listener() -> (Listener, watch::Sender<bool>, mpsc::Receiver<Grant>) {
    let (revoke, revoked) = watch::channel(false);
    let (tx, rx) = mpsc::channel(4);
    (
        Listener {
            peer: "viewer".into(),
            revoked,
            publish: Arc::new(move |grant| tx.try_send(grant).map_err(|_| denied())),
        },
        revoke,
        rx,
    )
}

struct LocalDial {
    pumps: mpsc::Sender<(JoinHandle<io::Result<()>>, oneshot::Receiver<()>)>,
}

#[async_trait::async_trait]
impl Dial for LocalDial {
    async fn open(&self, grant: Grant) -> io::Result<BoxStream> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let viewer = TcpStream::connect(addr).await?;
        let (host, _) = listener.accept().await?;
        let wrap = |tcp: TcpStream| -> io::Result<Stream> {
            tcp.set_nodelay(true)?;
            let mut stream = Stream::from(tcp, addr);
            stream.set_key(Key([7; 32]));
            Ok(stream)
        };
        let mut host = wrap(host)?;
        let (stream, local, closed) = transport::borrowed();
        let replay = Grant {
            peer_id: grant.peer_id.clone(),
            ..grant
        };
        redeem(grant, stream)?;
        assert!(redeem(replay, Box::new(duplex(1).0)).is_err());
        let (guard, released) = oneshot::channel();
        let viewer = transport::owned(wrap(viewer)?, guard)?;
        let drive = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = closed => Ok(()),
                result = transport::drive(&mut host, local) => result,
            }
        });
        self.pumps.send((drive, released)).await.unwrap();
        Ok(viewer)
    }
}

#[tokio::test]
async fn approved_streams_match_in_both_directions_even_if_grants_reorder() {
    async fn exchange(host: &mut BoxStream, viewer: &mut BoxStream, tag: u8) {
        host.write_u8(tag).await.unwrap();
        viewer.write_u8(tag + 10).await.unwrap();
        assert_eq!(viewer.read_u8().await.unwrap(), tag);
        assert_eq!(host.read_u8().await.unwrap(), tag + 10);
    }

    let (host, revoke, mut grants) = listener();
    let (pumps, mut tasks) = mpsc::channel(3);
    let viewer = Connector::new(Arc::new(LocalDial { pumps }), host.revoked.clone());
    let odd = StreamRole::Data {
        device_id: 1,
        generation: 1,
    };
    let even = StreamRole::Data {
        device_id: 2,
        generation: 1,
    };
    timeout(Duration::from_secs(3), async {
        let accept = async {
            tokio::try_join!(
                host.accept(StreamRole::Control),
                host.accept(odd),
                host.accept(even)
            )
            .unwrap()
        };
        let connect = async {
            let first = grants.recv().await.unwrap();
            let second = grants.recv().await.unwrap();
            let third = grants.recv().await.unwrap();
            let mut directions = [first.direction(), second.direction(), third.direction()];
            directions.sort_unstable();
            assert_eq!(directions, [0, 1, 2]);
            viewer.grant(third).unwrap();
            viewer.grant(second).unwrap();
            viewer.grant(first).unwrap();
            tokio::try_join!(
                viewer.open(StreamRole::Control),
                viewer.open(odd),
                viewer.open(even)
            )
            .unwrap()
        };
        let (mut hosts, mut clients) = tokio::join!(accept, connect);
        tokio::join!(
            exchange(&mut hosts.0, &mut clients.0, 1),
            exchange(&mut hosts.1, &mut clients.1, 2),
            exchange(&mut hosts.2, &mut clients.2, 3)
        );
        revoke.send_replace(true);
        assert!(host.accept(odd).await.is_err());
        assert!(viewer.open(even).await.is_err());
        drop((hosts, clients));
        for _ in 0..3 {
            let (drive, released) = tasks.recv().await.unwrap();
            drive.await.unwrap().unwrap();
            assert!(released.await.is_err());
        }
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn misplaced_expired_and_revoked_tickets_never_reach_the_proxy() {
    for cause in [
        "peer",
        "direction",
        "generation",
        "role",
        "expiry",
        "parent",
    ] {
        let (host, revoke, mut grants) = listener();
        let claim = host.accept(StreamRole::Data {
            device_id: 1,
            generation: 2,
        });
        let misuse = async {
            let mut grant = grants.recv().await.unwrap();
            match cause {
                "peer" => grant.peer_id = "other".into(),
                "direction" => grant.device_id = 2,
                "generation" => grant.generation = 1,
                "role" => {
                    grant.device_id = 0;
                    grant.generation = 0;
                }
                "expiry" => advance(TTL).await,
                _ => {
                    revoke.send_replace(true);
                }
            }
            assert!(redeem(grant, Box::new(duplex(1).0)).is_err(), "{cause}");
        };
        let (result, ()) = tokio::join!(claim, misuse);
        assert!(result.is_err(), "{cause}");
    }
}
