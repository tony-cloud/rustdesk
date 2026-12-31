use super::{hc_connection, Client, Data, ForwardTransport, Interface, LoginConfigHandler};
use crate::ui_session_interface::{InvokeUiSession, Session, SessionDataSender};
use base::message_proto::{message, misc, usb_bootstrap::Kind, Message, PeerInfo, UsbBootstrap};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    config::{self, use_ws, Config},
    log,
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    tokio::{self, time::timeout},
    ResultType, Stream,
};
use std::{
    io,
    marker::PhantomData,
    sync::{Arc, RwLock},
    time::Duration,
};
use tcdesk_usb::{transport, BoxStream, Dial, Grant, Parent};
use uuid::Uuid;

#[derive(Default)]
pub(super) enum Slot {
    #[default]
    Empty,
    Dial,
    Desktop {
        key: String,
        viewer_id: String,
        parent: Option<Parent>,
    },
}

impl LoginConfigHandler {
    pub(crate) fn revoke_usb(&mut self) {
        self.usb = Slot::Empty;
    }

    #[cfg(feature = "flutter")]
    pub(crate) fn usb_key(&self) -> Option<String> {
        match &self.usb {
            Slot::Desktop {
                key,
                parent: Some(_),
                ..
            } => Some(key.clone()),
            _ => None,
        }
    }
}

// Keep Client::start's route checks, including its service-side Transport V1 policy.
// Only Auto permits selecting a different leg from the ordinary desktop race.
pub(super) fn select_transport(
    selected: ForwardTransport,
    interface: &impl Interface,
) -> ResultType<(ForwardTransport, bool)> {
    if !matches!(interface.get_lch().read().unwrap().usb, Slot::Dial) {
        return Ok((selected, false));
    }
    ensure!(
        matches!(selected, ForwardTransport::Auto | ForwardTransport::Tcp) && !use_ws(),
        "USB sharing requires a permitted TCP route"
    );
    Ok((ForwardTransport::Tcp, true))
}

pub(super) struct Round {
    login: Arc<RwLock<LoginConfigHandler>>,
    key: String,
    dial: Option<Arc<dyn Dial>>,
}

impl Round {
    pub(super) fn begin<T: InvokeUiSession>(
        handler: &Session<T>,
        peer: &Stream,
        direct: bool,
        public_key: Option<&[u8]>,
        server_key: &str,
        token: &str,
    ) -> Option<Self> {
        if !transport::eligible(peer) || config::is_incoming_only() || use_ws() {
            return None;
        }
        let mut login = handler.lc.write().unwrap();
        if login.conn_type != ConnType::DEFAULT_CONN
            || login.switch_uuid.is_some()
            || login.is_view_only()
        {
            return None;
        }
        let dial = TcpDial::<T> {
            host_key: public_key?.try_into().ok()?,
            target: login.id.clone(),
            lan_id: login.lan_host_id.clone(),
            other_server: login.other_server.clone(),
            // Retrying a failed desktop punch can consume the entire 10-second ticket.
            force_relay: login.force_relay || !direct,
            server_key: server_key.to_owned(),
            token: if login.other_server.is_some() {
                String::new()
            } else {
                token.to_owned()
            },
            ui: PhantomData,
        };
        let mut viewer_id = Config::get_id();
        if login.other_server.is_some() {
            viewer_id = format!("{viewer_id}@{}", Config::get_rendezvous_server());
        }
        let key = format!("viewer:{}", Uuid::new_v4());
        login.usb = Slot::Desktop {
            key: key.clone(),
            viewer_id,
            parent: None,
        };
        Some(Self {
            login: handler.lc.clone(),
            key,
            dial: Some(Arc::new(dial)),
        })
    }

    pub(super) fn authorized(&mut self, info: &PeerInfo, sender: &SessionDataSender) {
        let Some(dial) = self.dial.take() else { return };
        if !supports_usb(info) {
            return;
        }
        let login = Arc::downgrade(&self.login);
        let key = self.key.clone();
        let sender = sender.clone();
        // A stalled local broker must not hold up the desktop login or video loop.
        tokio::spawn(async move {
            if !tcdesk_usb::available().await {
                return;
            }
            let Some(login) = login.upgrade() else { return };
            let mut login = login.write().unwrap();
            if login.is_view_only() {
                return;
            }
            let peer = login.lan_host_id.as_ref().unwrap_or(&login.id).clone();
            let Slot::Desktop {
                key: current,
                parent,
                ..
            } = &mut login.usb
            else {
                return;
            };
            if *current != key {
                return;
            }
            let Ok(guard) = tcdesk_usb::viewer(key, peer, dial) else {
                log::trace!("USB viewer unavailable for this connection");
                return;
            };
            let mut request = Message::new();
            request.set_usb_bootstrap(UsbBootstrap {
                kind: Kind::Request.into(),
                version: 1,
                ..Default::default()
            });
            if sender.send(Data::Message(request)).is_ok() {
                *parent = Some(guard);
            } else {
                log::trace!("Desktop closed before USB negotiation");
            }
        });
    }

    pub(super) fn receive(&self, reply: UsbBootstrap) {
        let mut login = self.login.write().unwrap();
        let Slot::Desktop {
            key,
            viewer_id,
            parent: Some(parent),
        } = &mut login.usb
        else {
            return;
        };
        if *key != self.key {
            return;
        }
        if parse_grant(reply, viewer_id)
            .and_then(|grant| parent.grant(grant).map_err(Into::into))
            .is_err()
        {
            log::trace!("Closing USB session after refused or invalid grant");
            login.usb = Slot::Empty;
        }
    }
}

impl Drop for Round {
    fn drop(&mut self) {
        let mut login = self.login.write().unwrap();
        if matches!(&login.usb, Slot::Desktop { key, .. } if *key == self.key) {
            login.usb = Slot::Empty;
        }
    }
}

fn supports_usb(info: &PeerInfo) -> bool {
    !info.displays.is_empty() && info.features.usb_tunnel == 1
}

fn parse_grant(reply: UsbBootstrap, viewer_id: &str) -> ResultType<Grant> {
    ensure!(
        reply.version == 1
            && reply.kind.enum_value() == Ok(Kind::Grant)
            && reply.peer_id == viewer_id
            && !viewer_id.is_empty(),
        "Unexpected USB grant"
    );
    let grant = Grant {
        ticket: reply
            .ticket
            .as_ref()
            .try_into()
            .context("Invalid USB ticket")?,
        peer_id: reply.peer_id,
        device_id: reply.device,
        generation: reply.generation,
    };
    ensure!(
        grant.valid() && reply.role == grant.role() && reply.direction == grant.direction(),
        "Invalid USB grant scope"
    );
    Ok(grant)
}

struct TcpDial<T> {
    host_key: [u8; 32],
    target: String,
    lan_id: Option<String>,
    other_server: Option<(String, String, String)>,
    force_relay: bool,
    server_key: String,
    token: String,
    ui: PhantomData<T>,
}

#[async_trait::async_trait]
impl<T: InvokeUiSession> Dial for TcpDial<T> {
    async fn open(&self, grant: Grant) -> io::Result<BoxStream> {
        timeout(Duration::from_secs(10), self.connect(grant))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(|error| io::Error::other(error.to_string()))
    }
}

impl<T: InvokeUiSession> TcpDial<T> {
    async fn connect(&self, grant: Grant) -> ResultType<BoxStream> {
        // Never reuse the desktop's direct/received flags, login credentials or
        // fingerprint prompt. A fresh UI has no handler to accept a changed LAN pin.
        let session = Session::<T>::default();
        {
            let mut login = session.lc.write().unwrap();
            login.initialize(
                self.target.clone(),
                ConnType::DEFAULT_CONN,
                None,
                self.force_relay,
                None,
                None,
                None,
                "",
            );
            login.other_server = self.other_server.clone();
            login.usb = Slot::Dial;
        }
        let ((mut peer, direct, pk, kcp, _), (feedback, rendezvous)) = Client::start(
            &self.target,
            &self.server_key,
            &self.token,
            ConnType::DEFAULT_CONN,
            session.clone(),
        )
        .await?;
        {
            let login = session.lc.read().unwrap();
            ensure!(
                kcp.is_none()
                    && !(direct && login.force_relay)
                    && login.lan_host_id == self.lan_id
                    && pk.as_deref() == Some(self.host_key.as_slice()),
                "USB connection does not match the desktop"
            );
        }
        transport::prepare(&mut peer)?;
        let guard = hc_connection(feedback, rendezvous, &self.token).await;
        redeem(&mut peer, grant).await?;
        Ok(transport::owned(peer, guard)?)
    }
}

async fn read_message(peer: &mut Stream) -> ResultType<Message> {
    let data = peer.next().await.context("USB connection closed")??;
    ensure!(
        (2..=8192).contains(&data.len()),
        "Invalid USB handshake size"
    );
    Ok(Message::parse_from_bytes(&data)?)
}

async fn redeem(peer: &mut Stream, grant: Grant) -> ResultType<()> {
    ensure!(
        read_message(peer).await?.has_hash(),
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
        match read_message(peer).await?.union {
            Some(message::Union::Misc(m))
                if matches!(m.union, Some(misc::Union::PermissionInfo(_))) => {}
            Some(message::Union::TestDelay(t)) if !t.from_client => {}
            Some(message::Union::UsbBootstrap(reply)) if reply == expected => return Ok(()),
            _ => bail!("Unexpected USB handshake reply"),
        }
    }
    bail!("Too many USB handshake records")
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{DisplayInfo, Features, Hash, Misc, PermissionInfo, TestDelay};
    use hbb_common::{
        sodiumoxide::crypto::secretbox::Key,
        tokio::net::{TcpListener, TcpStream},
    };

    #[test]
    fn desktop_must_explicitly_advertise_v1() {
        let mut info = PeerInfo {
            displays: vec![DisplayInfo::new()],
            ..Default::default()
        };
        assert!(!supports_usb(&info));
        info.features = Some(Features::new()).into();
        assert!(!supports_usb(&info));
        info.features.as_mut().unwrap().usb_tunnel = 2;
        assert!(!supports_usb(&info));
        info.features.as_mut().unwrap().usb_tunnel = 1;
        assert!(supports_usb(&info));
    }

    #[cfg(feature = "flutter")]
    #[tokio::test]
    async fn managed_view_only_prevents_usb_even_when_local_view_only_is_off() {
        use crate::{flutter::FlutterHandler, managed_policy::display::Rules};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut peer = Stream::from(TcpStream::connect(addr).await.unwrap(), addr);
        peer.set_key(Key([7; 32]));
        let session = Session::<FlutterHandler>::default();
        let begin = || Round::begin(&session, &peer, true, Some(&[7; 32]), "", "");
        session.lc.write().unwrap().config.view_only.v = false;
        assert!(begin().is_some());
        let snapshot = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "authority": "https://policy.example",
            "device_guid": "test-device", "enrollment_id": "test-enrollment",
            "revision": "1", "disposition": "active", "catalog_sha256": "test-catalog",
            "defaults": {}, "enforced": {
                "view-only": {"value": true, "scope": {"kind": "global", "id": "all"}}
            }
        }))
        .unwrap();
        session
            .lc
            .write()
            .unwrap()
            .capture_peer_display_with_rules(&Rules::from_snapshot(Some(snapshot)));
        assert!(begin().is_none());
    }

    fn grant() -> UsbBootstrap {
        UsbBootstrap {
            kind: Kind::Grant.into(),
            version: 1,
            role: 1,
            device: 7,
            generation: 3,
            direction: 1,
            ticket: vec![17; 32].into(),
            peer_id: "viewer".into(),
            ..Default::default()
        }
    }

    #[test]
    fn rejects_misdirected_grants() {
        assert!(parse_grant(grant(), "other").is_err());
        assert!(parse_grant(
            UsbBootstrap {
                direction: 2,
                ..grant()
            },
            "viewer"
        )
        .is_err());
        assert!(parse_grant(UsbBootstrap { role: 0, ..grant() }, "viewer").is_err());
    }

    #[tokio::test]
    async fn closing_desktop_revokes_usb_without_an_io_loop() {
        #[cfg(feature = "flutter")]
        type Handler = crate::flutter::FlutterHandler;
        #[cfg(not(feature = "flutter"))]
        type Handler = crate::ui::remote::SciterHandler;
        let session = Session::<Handler>::default();
        let key = format!("viewer:{}", Uuid::new_v4());
        let dial = TcpDial::<Handler> {
            host_key: [7; 32],
            target: "host".into(),
            lan_id: None,
            other_server: None,
            force_relay: false,
            server_key: String::new(),
            token: String::new(),
            ui: PhantomData,
        };
        let parent = tcdesk_usb::viewer(key.clone(), "host".into(), Arc::new(dial)).unwrap();
        session.lc.write().unwrap().usb = Slot::Desktop {
            key: key.clone(),
            viewer_id: "viewer".into(),
            parent: Some(parent),
        };
        let eligible = || {
            let status = tcdesk_usb::dispatch(&key, r#"{"op":"status"}"#);
            serde_json::from_str::<serde_json::Value>(&status).unwrap()["eligible"] == true
        };
        assert!(eligible());
        session.close();
        assert!(!eligible());
    }

    #[tokio::test]
    async fn encrypted_connection_redeems_only_the_granted_scope() {
        for wrong_scope in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut viewer = Stream::from(TcpStream::connect(addr).await.unwrap(), addr);
            let (tcp, from) = listener.accept().await.unwrap();
            let mut host = Stream::from(tcp, from);
            viewer.set_key(Key([7; 32]));
            host.set_key(Key([7; 32]));
            transport::prepare(&mut viewer).unwrap();
            let accept = async {
                let mut m = Message::new();
                m.set_hash(Hash::new());
                host.send(&m).await.unwrap();
                let request = read_message(&mut host).await.unwrap();
                let mut expected = grant();
                expected.kind = Kind::Redeem.into();
                assert_eq!(request.usb_bootstrap(), &expected);
                let mut permissions = Misc::new();
                permissions.set_permission_info(PermissionInfo::new());
                m.set_misc(permissions);
                host.send(&m).await.unwrap();
                m.set_test_delay(TestDelay::new());
                host.send(&m).await.unwrap();
                expected.kind = Kind::Ready.into();
                expected.ticket.clear();
                if wrong_scope {
                    expected.generation += 1;
                }
                m.set_usb_bootstrap(expected);
                host.send(&m).await.unwrap();
            };
            let dial = redeem(&mut viewer, parse_grant(grant(), "viewer").unwrap());
            let (_, result) = timeout(Duration::from_secs(3), async { tokio::join!(accept, dial) })
                .await
                .unwrap();
            assert_eq!(result.is_ok(), !wrong_scope);
        }
    }
}
