use crate::{transport_v1::authority::AuthorityCheck, ui_session_interface::ConnectionRoundState};
use base::message_proto::PeerInfo;
use hbb_common::tokio::sync::watch;
use std::sync::{Arc, Mutex};

pub enum DesktopNotice<'a> {
    Chat(&'a str),
    Permission(&'static str, bool),
    PeerInfoUpdate(&'a PeerInfo),
    InitialPeerInfo(&'a PeerInfo),
    TrustedDeviceError(&'a str),
}

pub struct DesktopPublication {
    round: u32,
    state: Arc<Mutex<ConnectionRoundState>>,
    close: watch::Receiver<bool>,
    authority: AuthorityCheck,
}

impl DesktopPublication {
    pub(super) fn new(
        round: u32,
        state: Arc<Mutex<ConnectionRoundState>>,
        close: watch::Receiver<bool>,
        authority: AuthorityCheck,
    ) -> Self {
        Self {
            round,
            state,
            close,
            authority,
        }
    }

    pub(crate) fn with_round<R>(&self, submit: impl FnOnce() -> R) -> Option<R> {
        let state = self.state.lock().unwrap();
        let close = state.transport_v1_close_for(self.round)?;
        if !state.is_connected() || !self.close.same_channel(&close) || *close.borrow() {
            return None;
        }
        Some(submit())
    }

    pub(crate) fn submit<R>(&self, submit: impl FnOnce() -> R) -> Option<R> {
        self.with_round(|| self.authority.with_current(|_| submit()))
            .flatten()
    }

    pub(crate) fn with_authority<R>(&self, submit: impl FnOnce() -> R) -> Option<R> {
        self.authority.with_current(|_| submit())
    }

    pub(super) fn authority(&self) -> AuthorityCheck {
        self.authority.clone()
    }
}
