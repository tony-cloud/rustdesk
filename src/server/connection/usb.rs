use super::{keys, Config, Connection};
use base::message_proto::{usb_bootstrap::Kind, LoginResponse, Message, UsbBootstrap};
use hbb_common::{
    log,
    rendezvous_proto::{control_permissions::Permission, ControlPermissions},
    tokio::{self, time::Instant},
    ResultType,
};
use std::{io, sync::Arc};
use tcdesk_usb::{transport, Grant, Parent};

const VERSION: u32 = 1;

pub(super) fn starts_login(msg: &Message) -> bool {
    #[cfg(target_os = "linux")]
    if crate::usb_host_cli::scoped() {
        return false;
    }
    msg.has_login_request()
        || (cfg!(feature = "flutter") && msg.switch_sides_response().lr.is_some())
}

// Dropping the parent also revokes pending grants on cancellation of _start.
pub(super) enum Host {
    Disabled,
    Candidate,
    Advertised,
    Active {
        key: String,
        _parent: Parent,
    },
    #[cfg(target_os = "linux")]
    Headless {
        guard: tokio::sync::oneshot::Sender<()>,
    },
}

impl Host {
    pub(super) fn new(is_kcp: bool) -> Self {
        if is_kcp {
            Self::Disabled
        } else {
            Self::Candidate
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn allows_cli(
        &mut self,
        msg: &Message,
        authorized: bool,
        tried_login: bool,
    ) -> bool {
        if !crate::usb_host_cli::allows(msg, authorized, tried_login) {
            return false;
        }
        if matches!(self, Self::Headless { .. })
            && msg.misc().close_reason() == "USB sharing stopped"
        {
            if let Self::Headless { guard } = std::mem::replace(self, Self::Disabled) {
                let _ = guard.send(());
            }
        }
        true
    }

    pub(super) fn revoke(&mut self) {
        #[cfg(target_os = "linux")]
        if matches!(self, Self::Headless { .. }) {
            *self = Self::Disabled;
        }
        if matches!(self, Self::Active { .. }) {
            *self = Self::Disabled;
        }
    }

    pub(super) fn dispatch(&self, request: &str) -> String {
        match self {
            Self::Active { key, .. } => tcdesk_usb::dispatch(key, request),
            _ => r#"{"available":false}"#.to_owned(),
        }
    }
}

fn message(record: UsbBootstrap) -> Message {
    let mut msg = Message::new();
    msg.set_usb_bootstrap(record);
    msg
}

fn grant_record(grant: Grant) -> UsbBootstrap {
    UsbBootstrap {
        kind: Kind::Grant.into(),
        version: VERSION,
        role: grant.role(),
        direction: grant.direction(),
        device: grant.device_id,
        generation: grant.generation,
        ticket: grant.ticket.to_vec().into(),
        peer_id: grant.peer_id,
        ..Default::default()
    }
}

fn redemption(record: &UsbBootstrap) -> Option<Grant> {
    if record.kind.enum_value() != Ok(Kind::Redeem) || record.version != VERSION {
        return None;
    }
    let grant = Grant {
        ticket: record.ticket.as_ref().try_into().ok()?,
        device_id: record.device,
        generation: record.generation,
        peer_id: record.peer_id.clone(),
    };
    (grant.valid() && grant.role() == record.role && grant.direction() == record.direction)
        .then_some(grant)
}

fn desktop_usb_allowed(access_mode: &str, permissions: Option<&ControlPermissions>) -> bool {
    access_mode != "view"
        && permissions.and_then(|p| crate::get_control_permission(p.permissions, Permission::usb))
            != Some(false)
}

impl Connection<'_> {
    fn allows_usb(&self) -> bool {
        desktop_usb_allowed(
            &Config::get_option(keys::OPTION_ACCESS_MODE),
            self.control_permissions.as_ref(),
        )
    }

    fn usb_transport(&self) -> bool {
        #[cfg(feature = "transport-v1")]
        if self.transport_v1.is_some() {
            return false;
        }
        matches!(self.usb, Host::Candidate) && transport::eligible(self.stream)
    }

    pub(super) async fn advertise_usb(&mut self, response: &mut LoginResponse) {
        if !response.has_peer_info()
            || !self.is_authed_remote_conn()
            || self.lr.my_id.is_empty()
            || !self.usb_transport()
        {
            return;
        }
        if let Some(features) = response.mut_peer_info().features.as_mut() {
            #[cfg(target_os = "linux")]
            if crate::usb_host_cli::scoped() {
                *features = base::message_proto::Features {
                    usb_tunnel: VERSION,
                    ..Default::default()
                };
                self.usb = Host::Advertised;
                eprintln!("authenticated_desktop");
                return;
            }
            if self.allows_usb() && tcdesk_usb::available().await && !self.tx_to_cm.is_closed() {
                features.usb_tunnel = VERSION;
                self.usb = Host::Advertised;
            }
        }
    }

    pub(super) async fn request_usb(&mut self, request: &UsbBootstrap) -> bool {
        let hello = UsbBootstrap {
            kind: Kind::Request.into(),
            version: VERSION,
            ..Default::default()
        };
        if !self.is_authed_remote_conn() || request != &hello {
            return false;
        }
        // A request can cross CM shutdown after the desktop received our offer.
        if self.tx_to_cm.is_closed() {
            self.reject_usb().await;
            return true;
        }
        if !matches!(self.usb, Host::Advertised) {
            return false;
        }
        let Some(tx) = self.inner.tx.clone() else {
            return false;
        };
        let grants = Arc::new(move |grant| {
            tx.send((Instant::now(), Arc::new(message(grant_record(grant)))))
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
        });
        #[cfg(target_os = "linux")]
        if crate::usb_host_cli::scoped() {
            match crate::usb_host_cli::import(self.lr.my_id.clone(), grants) {
                Ok(guard) => self.usb = Host::Headless { guard },
                Err(_) => self.reject_usb().await,
            }
            return true;
        }
        if !self.allows_usb() {
            self.reject_usb().await;
            return true;
        }
        let key = format!("host:{}", uuid::Uuid::new_v4());
        match tcdesk_usb::host(key.clone(), self.lr.my_id.clone(), grants) {
            Ok(parent) => {
                self.usb = Host::Active {
                    key,
                    _parent: parent,
                }
            }
            Err(_) => self.reject_usb().await,
        }
        true
    }

    async fn reject_usb(&mut self) {
        self.usb = Host::Disabled;
        self.send(message(UsbBootstrap {
            kind: Kind::Reject.into(),
            version: VERSION,
            ..Default::default()
        }))
        .await;
    }

    pub(super) async fn serve_usb(&mut self, record: &UsbBootstrap) {
        if self.login_scope.is_none()
            && self
                .unauthorized_id
                .as_ref()
                .is_some_and(|guard| !guard.is_evicted())
            && self.usb_transport()
        {
            if let Some(grant) = redemption(record) {
                if let Err(error) = self.run_usb_stream(grant, record).await {
                    log::trace!("USB stream closed: {error}");
                }
            }
        }
        // This connection never joined desktop services or a login session.
        self.post_conn_audit(serde_json::json!({ "action": "close" }));
    }

    async fn run_usb_stream(&mut self, grant: Grant, record: &UsbBootstrap) -> ResultType<()> {
        let (local, bridge, revoked) = transport::borrowed();
        tcdesk_usb::redeem(grant, local)?;
        self.unauthorized_id = None;
        let ready = message(UsbBootstrap {
            kind: Kind::Ready.into(),
            version: VERSION,
            role: record.role,
            device: record.device,
            generation: record.generation,
            direction: record.direction,
            peer_id: record.peer_id.clone(),
            ..Default::default()
        });
        tokio::select! {
            biased;
            _ = revoked => Ok(()),
            result = async {
                self.stream.send(&ready).await?;
                transport::drive(self.stream, bridge).await?;
                Ok(())
            } => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::protobuf::Message as _;

    #[test]
    fn desktop_usb_respects_view_mode_and_usb_denials() {
        assert!(desktop_usb_allowed("", None));
        let mut permissions = ControlPermissions {
            permissions: (1 << (2 * Permission::keyboard as u32))
                | (1 << (2 * Permission::tunnel as u32)),
            ..Default::default()
        };
        assert!(desktop_usb_allowed("", Some(&permissions)));
        permissions.permissions = 1 << (2 * Permission::usb as u32);
        assert!(!desktop_usb_allowed("full", Some(&permissions)));
        permissions.permissions = 2 << (2 * Permission::usb as u32);
        assert!(!desktop_usb_allowed("view", Some(&permissions)));
        let mut capped = Some(permissions);
        crate::managed_policy::Denials::from_snapshot(None).cap(&mut capped);
        assert!(!desktop_usb_allowed("", capped.as_ref()));
    }

    #[test]
    fn grant_and_redemption_never_encode_as_desktop_login() {
        for (device_id, generation, direction) in [(0, 0, 0), (1, 1, 1), (2, 3, 2)] {
            let mut record = grant_record(Grant {
                ticket: [42; 32],
                device_id,
                generation,
                peer_id: "viewer".into(),
            });
            assert_eq!(record.direction, direction);
            for kind in [Kind::Grant, Kind::Redeem] {
                record.kind = kind.into();
                let bytes = message(record.clone()).write_to_bytes().unwrap();
                let decoded = Message::parse_from_bytes(&bytes).unwrap();
                assert!(!decoded.has_login_request());
                assert!(!starts_login(&decoded));
                assert_eq!(decoded.usb_bootstrap(), &record);
                assert_eq!(redemption(&record).is_some(), kind == Kind::Redeem);
            }
        }
    }

    #[test]
    fn input_worker_waits_for_a_login() {
        use base::message_proto::SwitchSidesResponse;

        let mut msg = Message::new();
        msg.set_test_delay(Default::default());
        assert!(!starts_login(&msg));
        msg.set_login_request(Default::default());
        assert!(starts_login(&msg));
        msg.set_switch_sides_response(SwitchSidesResponse {
            lr: hbb_common::protobuf::MessageField::some(Default::default()),
            ..Default::default()
        });
        assert_eq!(starts_login(&msg), cfg!(feature = "flutter"));
    }

    #[test]
    fn redemption_requires_consistent_scope_and_full_ticket() {
        let mut record = UsbBootstrap {
            kind: Kind::Redeem.into(),
            version: VERSION,
            role: 1,
            device: 1,
            generation: 1,
            direction: 2,
            ticket: vec![42; 32].into(),
            peer_id: "viewer".into(),
            ..Default::default()
        };
        assert!(redemption(&record).is_none());
        record.direction = 1;
        record.role = 0;
        assert!(redemption(&record).is_none());
        record.role = 1;
        record.ticket = vec![42; 31].into();
        assert!(redemption(&record).is_none());
    }
}
