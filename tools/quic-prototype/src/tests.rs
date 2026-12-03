use std::{
    future::{poll_fn, Future},
    time::Duration,
};

use quinn::{rustls::pki_types::PrivatePkcs8KeyDer, ConnectionError};
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
    time::timeout,
};

use super::*;

const DEADLINE: Duration = Duration::from_secs(5);
const BLOCKED: Duration = Duration::from_millis(100);

fn listener() -> (Listener, CertificateDer<'static>) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();

    let server_key = KeyPair::generate().unwrap();
    let server_cert = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&server_key, &ca, &ca_key)
        .unwrap();
    let key = PrivatePkcs8KeyDer::from(server_key.serialize_der());
    let listener = Listener::bind(vec![server_cert.der().clone()], key.into()).unwrap();
    (listener, ca.der().clone())
}

async fn connect(
    listener: &Listener,
    root: CertificateDer<'static>,
) -> ((Client, QuicDuplex), (ConnectionControl, QuicDuplex)) {
    let (client, server) = tokio::join!(
        async {
            let (client, mut stream) =
                Client::connect(listener.local_addr().unwrap(), "localhost", root)
                    .await
                    .unwrap();
            stream.write_all(b"a").await.unwrap();
            (client, stream)
        },
        listener.accept(),
    );
    (client, server.unwrap().unwrap())
}

#[tokio::test]
async fn bidirectional_data_survives_client_rebind_on_the_same_stream() {
    fn assert_stream_bounds<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static>() {}

    assert_stream_bounds::<QuicDuplex>();
    timeout(DEADLINE, async {
        let (listener, root) = listener();
        let ((client, mut outgoing), (server, mut incoming)) = connect(&listener, root).await;
        let client_id = client.control().stable_id();
        let server_id = server.stable_id();
        let stream_id = outgoing.id();
        assert_eq!(incoming.id(), stream_id);
        let old_address = client.local_addr().unwrap();
        assert_eq!(server.remote_addr(), old_address);

        assert_eq!(incoming.read_u8().await.unwrap(), b'a');
        incoming.write_all(b"before").await.unwrap();
        let mut before = [0; 6];
        outgoing.read_exact(&mut before).await.unwrap();
        assert_eq!(&before, b"before");

        let new_address = client.rebind().unwrap();
        assert_ne!(new_address.port(), old_address.port());
        assert_eq!(client.local_addr().unwrap(), new_address);
        outgoing.write_all(b"after").await.unwrap();
        let mut after = [0; 5];
        incoming.read_exact(&mut after).await.unwrap();
        assert_eq!(&after, b"after");
        incoming.write_all(b"reply").await.unwrap();
        let mut reply = [0; 5];
        outgoing.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"reply");

        assert_eq!(server.remote_addr(), new_address);
        assert_eq!(client.control().stable_id(), client_id);
        assert_eq!(server.stable_id(), server_id);
        assert_eq!(outgoing.id(), stream_id);
        assert_eq!(incoming.id(), stream_id);
    })
    .await
    .expect("loopback exchange and rebind must complete");
}

#[tokio::test]
async fn trusted_server_certificate_with_wrong_name_is_refused() {
    timeout(DEADLINE, async {
        let (listener, root) = listener();
        let (client, server) = tokio::join!(
            Client::connect(listener.local_addr().unwrap(), "wrong.example", root),
            listener.accept(),
        );
        let error = client.err().expect("wrong hostname must fail");
        assert!(matches!(
            error.downcast_ref::<ConnectionError>(),
            Some(ConnectionError::TransportError(_))
        ));
        assert!(error.to_string().contains("not valid for name"), "{error}");
        assert!(server.is_err());
    })
    .await
    .expect("the TLS handshake must reject the wrong name");
}

#[tokio::test]
async fn flow_control_bounds_writes_and_close_wakes_a_blocked_writer() {
    timeout(DEADLINE, async {
        let (listener, root) = listener();
        let ((client, mut outgoing), (_server, _incoming)) = connect(&listener, root).await;
        let window = WINDOW_BYTES as usize;
        let data = vec![0x5a; 2 * window];
        let mut accepted = 1; // The first byte opened the stream and is still unread.
        while accepted < window {
            let written = outgoing.write(&data).await.unwrap();
            assert!(written > 0);
            accepted += written;
            assert!(accepted <= window);
        }

        assert!(timeout(BLOCKED, outgoing.write(b"blocked")).await.is_err());

        let (parked, wait_for_park) = oneshot::channel();
        let writer = tokio::spawn(async move {
            let mut parked = Some(parked);
            let write = outgoing.write(b"still blocked");
            tokio::pin!(write);
            poll_fn(|cx| {
                let result = write.as_mut().poll(cx);
                if let (Poll::Pending, Some(parked)) = (&result, parked.take()) {
                    parked.send(()).unwrap();
                }
                result
            })
            .await
        });
        wait_for_park.await.expect("writer must become blocked");
        client.control().close();
        assert!(timeout(Duration::from_secs(1), writer)
            .await
            .expect("close must wake the blocked write")
            .expect("writer task must complete")
            .is_err());
    })
    .await
    .expect("flow-control test must complete");
}
