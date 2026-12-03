use std::{
    fs,
    future::{poll_fn, Future},
    io,
    net::SocketAddr,
    path::PathBuf,
    task::Poll,
    time::{Duration, Instant},
};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
    sync::watch,
    time::timeout,
};

use crate::driver::{config, Leg, Status, STAGING, STREAM_WINDOW};

const DNS: &str = "relay.quiche.test";
const DEADLINE: Duration = Duration::from_secs(5);
const PARKED: Duration = Duration::from_millis(100);
const CANCEL_LIMIT: Duration = Duration::from_millis(250);

struct Certs {
    _dir: tempfile::TempDir,
    ca: PathBuf,
    unrelated_ca: PathBuf,
    leaf: PathBuf,
    key: PathBuf,
}

impl Certs {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ca_key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(DnType::CommonName, "quiche fixture CA");
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let root = params.clone().self_signed(&ca_key).unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, "unrelated quiche fixture CA");
        let unrelated = params.self_signed(&KeyPair::generate().unwrap()).unwrap();

        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf_params = CertificateParams::new(vec![DNS.into()]).unwrap();
        leaf_params.distinguished_name.push(DnType::CommonName, DNS);
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = leaf_params.signed_by(&leaf_key, &root, &ca_key).unwrap();

        let ca_pem = root.pem();
        let ca = dir.path().join("ca.pem");
        let unrelated_ca = dir.path().join("unrelated-ca.pem");
        let leaf_path = dir.path().join("leaf.pem");
        let key = dir.path().join("leaf-key.pem");
        fs::write(&ca, &ca_pem).unwrap();
        fs::write(&unrelated_ca, unrelated.pem()).unwrap();
        fs::write(&leaf_path, leaf.pem()).unwrap();
        fs::write(&key, leaf_key.serialize_pem()).unwrap();

        Self {
            _dir: dir,
            ca,
            unrelated_ca,
            leaf: leaf_path,
            key,
        }
    }

    #[cfg(feature = "openssl-coexistence")]
    fn native_tls_round_trip(&self) -> crate::driver::Result<()> {
        use native_tls::{Certificate, TlsConnector};
        use openssl::ssl::{SslAcceptor, SslMethod};
        use std::{
            io::{Read, Write},
            net::{TcpListener, TcpStream},
            thread,
        };

        use crate::driver::Result;

        let version = openssl::version::version();
        assert!(
            version.starts_with("OpenSSL "),
            "OpenSSL resolved to {version}"
        );
        let mut acceptor = SslAcceptor::mozilla_intermediate(SslMethod::tls_server())?;
        acceptor.set_certificate_chain_file(&self.leaf)?;
        acceptor.set_private_key_file(&self.key, openssl::ssl::SslFiletype::PEM)?;
        acceptor.check_private_key()?;
        let acceptor = acceptor.build();
        let mut connector = TlsConnector::builder();
        connector.add_root_certificate(Certificate::from_pem(&fs::read(&self.ca)?)?);
        let connector = connector.build()?;

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let outgoing = TcpStream::connect_timeout(&listener.local_addr()?, DEADLINE)?;
        let (incoming, _) = listener.accept()?;
        for socket in [&outgoing, &incoming] {
            socket.set_read_timeout(Some(DEADLINE))?;
            socket.set_write_timeout(Some(DEADLINE))?;
        }

        let server = thread::spawn(move || -> Result<()> {
            let mut tls = acceptor.accept(incoming)?;
            let mut received = [0; 6];
            tls.read_exact(&mut received)?;
            assert_eq!(&received, b"native");
            tls.write_all(b"openssl")?;
            Ok(())
        });
        let result = (|| -> Result<()> {
            let mut tls = connector.connect(DNS, outgoing)?;
            tls.write_all(b"native")?;
            let mut received = [0; 7];
            tls.read_exact(&mut received)?;
            assert_eq!(&received, b"openssl");
            Ok(())
        })();
        let server = server.join().unwrap();
        result?;
        server?;
        eprintln!("verified native-tls client to {version} server");
        Ok(())
    }

    async fn pair(&self, dns: &str, trusted: bool) -> (Leg, Leg, SocketAddr, SocketAddr) {
        let client = loopback().await;
        let server = loopback().await;
        let client_addr = client.local_addr().unwrap();
        let server_addr = server.local_addr().unwrap();

        let mut client_config = config(false).unwrap();
        client_config.verify_peer(true);
        let ca = if trusted {
            &self.ca
        } else {
            &self.unrelated_ca
        };
        client_config
            .load_verify_locations_from_file(ca.to_str().unwrap())
            .unwrap();

        let mut server_config = config(true).unwrap();
        server_config
            .load_cert_chain_from_pem_file(self.leaf.to_str().unwrap())
            .unwrap();
        server_config
            .load_priv_key_from_pem_file(self.key.to_str().unwrap())
            .unwrap();

        (
            Leg::connect(client, server_addr, dns, client_config).unwrap(),
            Leg::listen(server, server_config),
            client_addr,
            server_addr,
        )
    }
}

async fn loopback() -> UdpSocket {
    UdpSocket::bind(("127.0.0.1", 0)).await.unwrap()
}

async fn wait_for(status: &mut watch::Receiver<Status>, predicate: impl Fn(&Status) -> bool) {
    let matched = matches!(
        timeout(DEADLINE, status.wait_for(|s| s.failure.is_some() || predicate(s))).await,
        Ok(Ok(snapshot)) if predicate(&snapshot)
    );
    assert!(
        matched,
        "driver status never matched: {:?}",
        &*status.borrow()
    );
}

async fn read_bytes(leg: &mut Leg, expected: &[u8]) {
    let mut received = vec![0; expected.len()];
    leg.app.read_exact(&mut received).await.unwrap();
    assert_eq!(received, expected);
}

#[tokio::test]
async fn verified_stream_survives_a_validated_source_port_change() {
    let certs = Certs::new();

    timeout(DEADLINE, async {
        let (mut client, mut relay, old, relay_addr) = certs.pair(DNS, true).await;
        wait_for(&mut client.status, |s| s.established == 1 && s.spare_cid).await;
        wait_for(&mut relay.status, |s| s.established == 1 && s.spare_cid).await;
        client.app.write_all(b"viewer before").await.unwrap();
        read_bytes(&mut relay, b"viewer before").await;
        relay.app.write_all(b"relay before").await.unwrap();
        read_bytes(&mut client, b"relay before").await;
        let before = (
            client.status.borrow().clone(),
            relay.status.borrow().clone(),
        );

        let candidate = loopback().await;
        let new = candidate.local_addr().unwrap();
        assert_ne!(old.port(), new.port());
        client.hold_candidate.send_replace(true);
        client.rebind(candidate).await.unwrap();
        wait_for(&mut relay.status, |s| {
            s.unvalidated == Some((relay_addr, new))
        })
        .await;

        client
            .app
            .write_all(b"buffered during probe")
            .await
            .unwrap();
        wait_for(&mut relay.status, |s| {
            s.withheld && s.unvalidated == Some((relay_addr, new))
        })
        .await;
        assert!(timeout(PARKED, relay.app.read_u8()).await.is_err());
        assert_eq!(relay.status.borrow().unvalidated, Some((relay_addr, new)));
        assert_ne!(relay.status.borrow().validated, Some((relay_addr, new)));

        client.hold_candidate.send_replace(false);
        wait_for(&mut client.status, |s| {
            s.validated == Some((new, relay_addr)) && s.active == Some((new, relay_addr))
        })
        .await;
        wait_for(&mut relay.status, |s| {
            s.validated == Some((relay_addr, new)) && s.active == Some((relay_addr, new))
        })
        .await;
        read_bytes(&mut relay, b"buffered during probe").await;
        let payload = (0..32_768).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        tokio::join!(
            async { client.app.write_all(&payload).await.unwrap() },
            read_bytes(&mut relay, &payload),
        );
        relay.app.write_all(b"relay after").await.unwrap();
        read_bytes(&mut client, b"relay after").await;

        let after = (
            client.status.borrow().clone(),
            relay.status.borrow().clone(),
        );
        assert_eq!(before.0.active, Some((old, relay_addr)));
        assert_eq!(before.1.active, Some((relay_addr, old)));
        assert_eq!(after.0.established, 1);
        assert_eq!(after.1.established, 1);
        assert!(after.0.cwnd > 0 && after.1.cwnd > 0);
        assert!(after.0.sent > before.0.sent && after.1.sent > before.1.sent);
        eprintln!("validated stream 0 migration: {old} -> {new}; client {after:?}");
        client.close();
        relay.close();
        client.join().await.unwrap();
        relay.join().await.unwrap();
    })
    .await
    .unwrap();
}

#[cfg(feature = "openssl-coexistence")]
#[tokio::test]
async fn real_openssl_and_native_tls_coexist_with_quiche() {
    let certs = Certs::new();
    let certs = tokio::task::spawn_blocking(move || {
        certs.native_tls_round_trip().unwrap();
        certs
    })
    .await
    .unwrap();
    let (mut client, mut relay, _, _) = certs.pair(DNS, true).await;
    wait_for(&mut client.status, |s| s.established == 1).await;
    wait_for(&mut relay.status, |s| s.established == 1).await;
    client.close();
    relay.close();
    client.join().await.unwrap();
    relay.join().await.unwrap();
}

#[tokio::test]
async fn wrong_name_and_untrusted_ca_fail_in_the_handshake() {
    let certs = Certs::new();
    for (dns, trusted) in [("wrong.quiche.test", true), (DNS, false)] {
        let (client, relay, _, _) = certs.pair(dns, trusted).await;
        let status = client.status.clone();
        let failure = timeout(DEADLINE, client.join()).await.unwrap().unwrap_err();
        assert_eq!(
            failure.downcast_ref::<quiche::Error>(),
            Some(&quiche::Error::TlsFail),
            "{failure}"
        );
        assert_eq!(status.borrow().established, 0);
        relay.close();
        // The other leg may already have processed the client's TLS alert.
        if let Err(error) = relay.join().await {
            eprintln!("relay rejected handshake: {error}");
        }
    }
}

async fn fill_until_parked(client: &mut Leg, byte: u8) -> usize {
    let mut total = 0;
    let block = [byte; STAGING];
    while let Ok(result) = timeout(PARKED, client.app.write(&block)).await {
        let len = result.unwrap();
        assert!(len > 0);
        total += len;
        assert!(total <= STREAM_WINDOW as usize + 4 * STAGING);
    }
    assert!(total > STAGING);
    total
}

#[tokio::test]
async fn cancelling_and_closing_a_backpressured_writer() {
    timeout(DEADLINE, async {
        let certs = Certs::new();
        let (mut client, mut relay, _, _) = certs.pair(DNS, true).await;
        wait_for(&mut client.status, |s| s.established == 1).await;

        let accepted = fill_until_parked(&mut client, 37).await;
        assert!(timeout(PARKED, client.app.write(b"cancelled")).await.is_err());

        relay.app.write_all(b"reverse").await.unwrap();
        read_bytes(&mut client, b"reverse").await;
        read_bytes(&mut relay, &vec![37; accepted]).await;
        client.app.write_all(b"after cancel").await.unwrap();
        read_bytes(&mut relay, b"after cancel").await;

        fill_until_parked(&mut client, 41).await;
        let close = client.closed.clone();
        let latency = {
            let write = client.app.write(b"pending close");
            tokio::pin!(write);
            poll_fn(|cx| {
                assert!(matches!(write.as_mut().poll(cx), Poll::Pending));
                Poll::Ready(())
            }).await;
            let started = Instant::now();
            close.send_replace(true);
            let error = timeout(CANCEL_LIMIT, write).await.unwrap().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            started.elapsed()
        };
        assert!(latency <= CANCEL_LIMIT);

        let client_status = client.status.borrow().clone();
        let relay_status = relay.status.borrow().clone();
        let peaks = (client_status.write_peak, relay_status.read_peak);
        assert!(peaks.0 > 0 && peaks.0 <= STAGING && peaks.1 > 0 && peaks.1 <= STAGING);
        eprintln!("flow-control pause after {accepted} bytes; driver peaks {peaks:?}; close wake {latency:?}");
        relay.close();
        client.join().await.unwrap();
        relay.join().await.unwrap();
    }).await.unwrap();
}
