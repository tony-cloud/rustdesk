use super::{
    desktop_ingress::{self, DesktopPhase, DesktopRole, MAX_CONTROL_PLAINTEXT},
    desktop_io::{DesktopEgress, DesktopError},
    session::{RecordPermit, ReserveError},
};
use crate::client::Data;
use base::message_proto::{message, Message};
use hbb_common::{
    protobuf::Message as _,
    tokio::{
        self,
        sync::{mpsc, Notify},
    },
};
use std::{
    collections::VecDeque,
    mem::size_of,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

const PREFIX_SLOTS: usize = 64;
const PREFIX_BYTES: usize = 8 * 1024 * 1024;
// The selected UI wire subset contains a few small nested messages and lists.
const DECODED_CONTROL_OVERHEAD: usize = 2048;

pub(crate) struct DesktopSender {
    direct: mpsc::UnboundedSender<Data>,
    state: Mutex<State>,
    local_close: AtomicBool,
    wake: Notify,
    changed: Notify,
}

enum State {
    Selecting(Prefix),
    Base,
    Selected(Selected),
    Closed(Option<DesktopError>),
}

#[derive(Default)]
struct Prefix {
    bytes: usize,
    pending: VecDeque<Pending>,
}

struct Selected {
    egress: DesktopEgress,
    authorized: bool,
    pending: VecDeque<Admitted>,
}

struct Admitted {
    pending: Pending,
    permit: RecordPermit,
}

pub(crate) struct DesktopCommand {
    pub(crate) data: Data,
    pub(crate) permit: RecordPermit,
}

struct Pending {
    body: Body,
    bytes: usize,
    prelogin_suppressed: bool,
    login_only: bool,
}

enum Body {
    Plain(Data),
    Encoded(Vec<u8>),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    InitialClipboard(usize, Vec<u8>),
}

impl Pending {
    fn owned_heap_bytes(data: &Data) -> Result<usize, DesktopError> {
        let bytes = match data {
            Data::Message(message) => {
                usize::try_from(message.compute_size()).map_err(|_| ReserveError::TooLarge)?
            }
            Data::Login((user, os_password, password, _)) => user
                .capacity()
                .saturating_add(os_password.capacity())
                .saturating_add(password.capacity()),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            Data::InitialClipboard(_, Some(message)) => {
                usize::try_from(message.compute_size()).map_err(|_| ReserveError::TooLarge)?
            }
            Data::SendFiles((_, _, path, to, ..))
            | Data::AddJob((_, _, path, to, ..))
            | Data::RenameFile((_, path, to, _))
            | Data::ElevateWithLogon(path, to) => path.capacity().saturating_add(to.capacity()),
            Data::RemoveDirAll((_, path, ..))
            | Data::RemoveDir((_, path))
            | Data::RemoveFile((_, path, ..))
            | Data::CreateDir((_, path, _))
            | Data::AddPortForward((_, path, _))
            | Data::TakeScreenshot((_, path)) => path.capacity(),
            _ => 0,
        };
        Ok(bytes)
    }

    fn prelogin_suppressed(data: &Data) -> bool {
        match data {
            Data::Message(message) => matches!(
                message.union.as_ref(),
                Some(
                    message::Union::MouseEvent(_)
                        | message::Union::KeyEvent(_)
                        | message::Union::PointerDeviceEvent(_)
                        | message::Union::Clipboard(_)
                        | message::Union::MultiClipboards(_)
                        | message::Union::Cliprdr(_)
                )
            ),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            Data::InitialClipboard(..) => true,
            _ => false,
        }
    }

    fn new(data: Data, heap_bytes: usize) -> Result<Self, (DesktopError, Data)> {
        let prelogin_suppressed = Self::prelogin_suppressed(&data);
        let login_only = match &data {
            Data::Login(_) => true,
            Data::Message(message) => matches!(
                message.union.as_ref(),
                Some(message::Union::LoginRequest(_) | message::Union::Auth2fa(_))
            ),
            _ => false,
        };
        let body = match data {
            Data::Message(message) => match message.write_to_bytes() {
                Ok(bytes) => Body::Encoded(bytes),
                Err(_) => return Err((DesktopError::OutsideEnvelope, Data::Message(message))),
            },
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            Data::InitialClipboard(generation, Some(message)) => match message.write_to_bytes() {
                Ok(bytes) => Body::InitialClipboard(generation, bytes),
                Err(_) => {
                    return Err((
                        DesktopError::OutsideEnvelope,
                        Data::InitialClipboard(generation, Some(message)),
                    ))
                }
            },
            data => Body::Plain(data),
        };
        let represented_heap = match &body {
            Body::Encoded(bytes) => bytes.capacity(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            Body::InitialClipboard(_, bytes) => bytes.capacity(),
            _ => heap_bytes,
        };
        Ok(Self {
            body,
            bytes: size_of::<Self>() + represented_heap,
            prelogin_suppressed,
            login_only,
        })
    }

    fn admit_prefix(&self, egress: &DesktopEgress) -> Result<Option<RecordPermit>, DesktopError> {
        if self.prelogin_suppressed {
            return Ok(None);
        }
        let plaintext = match &self.body {
            Body::Encoded(bytes) => {
                desktop_ingress::preflight(DesktopRole::Host, DesktopPhase::Login, bytes)
                    .map_err(|_| DesktopError::OutsideEnvelope)?;
                bytes.len()
            }
            Body::Plain(Data::Login(_)) if self.bytes <= MAX_CONTROL_PLAINTEXT => {
                MAX_CONTROL_PLAINTEXT
            }
            Body::Plain(Data::ResetDecoder(_)) => 0,
            _ => return Err(DesktopError::OutsideEnvelope),
        };
        let retained = self.bytes.saturating_add(DECODED_CONTROL_OVERHEAD);
        Ok(Some(egress.try_reserve(retained, plaintext)?))
    }

    fn into_data(self) -> Result<Data, DesktopError> {
        let decode = |bytes: Vec<u8>| {
            Message::parse_from_bytes(&bytes).map_err(|_| DesktopError::OutsideEnvelope)
        };
        match self.body {
            Body::Plain(data) => Ok(data),
            Body::Encoded(bytes) => Ok(Data::Message(decode(bytes)?)),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            Body::InitialClipboard(generation, bytes) => {
                Ok(Data::InitialClipboard(generation, Some(decode(bytes)?)))
            }
        }
    }
}

impl DesktopSender {
    pub(crate) fn new(direct: mpsc::UnboundedSender<Data>) -> Self {
        Self {
            direct,
            state: Mutex::new(State::Selecting(Prefix::default())),
            local_close: AtomicBool::new(false),
            wake: Notify::new(),
            changed: Notify::new(),
        }
    }

    /// The candidate never publishes its raw sender until the entire prefix has
    /// been handed to the ordinary receiver under the same lock as new sends.
    pub(crate) fn select_base(&self) -> Result<(), DesktopError> {
        let mut state = self.state.lock().unwrap();
        if matches!(*state, State::Base) {
            return Ok(());
        }
        let State::Selecting(prefix) = &mut *state else {
            return Err(DesktopError::Closed);
        };
        let result = prefix.pending.drain(..).try_for_each(|pending| {
            self.direct
                .send(pending.into_data()?)
                .map_err(|_| DesktopError::Closed)
        });
        *state = match result {
            Ok(()) => State::Base,
            Err(error) => State::Closed(Some(error)),
        };
        self.changed.notify_waiters();
        result
    }

    pub(crate) fn base_sender(&self) -> Option<mpsc::UnboundedSender<Data>> {
        matches!(*self.state.lock().unwrap(), State::Base).then(|| self.direct.clone())
    }

    pub(crate) fn select_recovery(&self, egress: &DesktopEgress) -> Result<(), DesktopError> {
        let mut state = self.state.lock().unwrap();
        let State::Selecting(prefix) = &mut *state else {
            return Err(DesktopError::Closed);
        };
        // Reserve the whole prefix before exposing any of it or admitting later sends.
        let admitted = prefix
            .pending
            .iter()
            .map(|pending| pending.admit_prefix(egress))
            .collect::<Result<Vec<_>, _>>();
        match admitted {
            Ok(permits) => {
                let pending = prefix
                    .pending
                    .drain(..)
                    .zip(permits)
                    .filter_map(|(pending, permit)| {
                        Some(Admitted {
                            pending,
                            permit: permit?,
                        })
                    })
                    .collect();
                *state = State::Selected(Selected {
                    egress: egress.clone(),
                    authorized: false,
                    pending,
                });
                self.wake.notify_one();
                self.changed.notify_waiters();
                Ok(())
            }
            Err(error) => {
                *state = State::Closed(Some(error));
                drop(state);
                egress.retire();
                self.notify_closed();
                Err(error)
            }
        }
    }

    /// Suppress login commands still queued by the UI when the accepted login won
    /// the race. Work valid in both phases keeps its original position.
    pub(crate) fn authorize(&self) -> Result<(), DesktopError> {
        let mut state = self.state.lock().unwrap();
        let State::Selected(selected) = &mut *state else {
            return Err(DesktopError::Closed);
        };
        selected.egress.budget().check_open()?;
        selected
            .pending
            .retain(|command| !command.pending.login_only);
        selected.authorized = true;
        Ok(())
    }

    pub(crate) fn try_send(&self, data: Data) -> Result<(), (DesktopError, Data)> {
        if matches!(data, Data::Close) {
            return self.close_locally().map_err(|error| (error, Data::Close));
        }
        let mut state = self.state.lock().unwrap();
        match &mut *state {
            State::Base => self
                .direct
                .send(data)
                .map_err(|error| (DesktopError::Closed, error.0)),
            State::Closed(error) => Err((error.unwrap_or(DesktopError::Closed), data)),
            State::Selecting(prefix) => {
                let estimate = match Pending::owned_heap_bytes(&data) {
                    Ok(heap) => heap,
                    Err(error) => return Err((error, data)),
                };
                let available = PREFIX_BYTES - prefix.bytes;
                if estimate.saturating_add(size_of::<Pending>()) > PREFIX_BYTES {
                    return Err((ReserveError::TooLarge.into(), data));
                }
                if prefix.pending.len() >= PREFIX_SLOTS
                    || estimate + size_of::<Pending>() > available
                {
                    return Err((ReserveError::Full.into(), data));
                }
                let pending = Pending::new(data, estimate)?;
                if pending.bytes > available {
                    return Err(pending.return_data(ReserveError::Full.into()));
                }
                prefix.bytes += pending.bytes;
                prefix.pending.push_back(pending);
                Ok(())
            }
            State::Selected(selected) => {
                if !selected.authorized && Pending::prelogin_suppressed(&data) {
                    return Ok(());
                }
                let estimate = match Pending::owned_heap_bytes(&data) {
                    Ok(estimate) => estimate,
                    Err(error) => return Err((error, data)),
                };
                if estimate > MAX_CONTROL_PLAINTEXT {
                    return Err((ReserveError::TooLarge.into(), data));
                }
                let plaintext = match &data {
                    Data::Message(_) => estimate,
                    Data::Login(_) if !selected.authorized => MAX_CONTROL_PLAINTEXT,
                    Data::ResetDecoder(_) => 0,
                    _ => return Err((DesktopError::OutsideEnvelope, data)),
                };
                let retained = size_of::<Pending>() + estimate + DECODED_CONTROL_OVERHEAD;
                let permit = match selected.egress.try_reserve(retained, plaintext) {
                    Ok(permit) => permit,
                    Err(error) => return Err((error, data)),
                };
                let pending = Pending::new(data, estimate)?;
                let validated = match &pending.body {
                    Body::Encoded(bytes) => {
                        let phase = if selected.authorized {
                            DesktopPhase::Active
                        } else {
                            DesktopPhase::Login
                        };
                        desktop_ingress::preflight(DesktopRole::Host, phase, bytes).is_ok()
                    }
                    _ => true,
                };
                if !validated || pending.bytes > size_of::<Pending>() + estimate {
                    return Err(pending.return_data(DesktopError::OutsideEnvelope));
                }
                selected.pending.push_back(Admitted { pending, permit });
                self.wake.notify_one();
                Ok(())
            }
        }
    }

    pub(crate) fn send(&self, data: Data) -> Result<(), DesktopError> {
        self.try_send(data).map_err(|(error, _)| {
            self.fail(error);
            error
        })
    }

    pub(crate) fn pop(&self) -> Result<Option<DesktopCommand>, DesktopError> {
        let command = match &mut *self.state.lock().unwrap() {
            State::Selected(selected) => {
                selected.egress.budget().check_open()?;
                selected.pending.pop_front()
            }
            State::Closed(error) => return Err(error.unwrap_or(DesktopError::Closed)),
            _ => None,
        };
        command
            .map(|command| {
                Ok(DesktopCommand {
                    data: command.pending.into_data()?,
                    permit: command.permit,
                })
            })
            .transpose()
    }

    pub(crate) fn explicitly_closed(&self) -> bool {
        self.local_close.load(Ordering::Acquire)
    }

    pub(crate) fn check_open(&self) -> Result<(), DesktopError> {
        match &*self.state.lock().unwrap() {
            State::Closed(error) => Err(error.unwrap_or(DesktopError::Closed)),
            State::Selected(selected) => selected.egress.budget().check_open().map_err(Into::into),
            State::Base | State::Selecting(_) => Ok(()),
        }
    }

    pub(crate) async fn wake(&self) {
        self.wake.notified().await;
    }

    pub(crate) async fn closed(&self) {
        loop {
            let changed = self.changed.notified();
            let selected = match &*self.state.lock().unwrap() {
                State::Closed(_) => return,
                State::Selected(selected) => Some(selected.egress.clone()),
                State::Selecting(_) | State::Base => None,
            };
            tokio::select! {
                biased;
                _ = changed => {},
                _ = async {
                    if let Some(egress) = selected {
                        egress.closed().await;
                    } else {
                        self.direct.closed().await;
                    }
                } => return,
            }
        }
    }

    pub(crate) fn retire(&self) {
        self.finish(None);
    }

    fn fail(&self, error: DesktopError) {
        self.finish(Some(error));
    }

    fn finish(&self, error: Option<DesktopError>) {
        let mut state = self.state.lock().unwrap();
        if matches!(*state, State::Closed(_)) {
            return;
        }
        let retired = std::mem::replace(&mut *state, State::Closed(error));
        drop(state);
        if let State::Selected(selected) = retired {
            selected.egress.retire();
        } else if error.is_some() {
            // Wake the old receiver if the selected transport has not been installed.
            if self.direct.send(Data::Close).is_err() {
                self.changed.notify_waiters();
            }
        }
        self.notify_closed();
    }

    fn close_locally(&self) -> Result<(), DesktopError> {
        self.local_close.store(true, Ordering::Release);
        let mut state = self.state.lock().unwrap();
        match std::mem::replace(&mut *state, State::Closed(None)) {
            State::Selected(selected) => {
                drop(state);
                selected.egress.retire();
            }
            State::Selecting(_) | State::Base => {
                let result = self
                    .direct
                    .send(Data::Close)
                    .map_err(|_| DesktopError::Closed);
                self.notify_closed();
                return result;
            }
            State::Closed(error) => {
                *state = State::Closed(error);
            }
        }
        self.notify_closed();
        Ok(())
    }

    fn notify_closed(&self) {
        self.wake.notify_one();
        self.changed.notify_waiters();
    }
}

impl Pending {
    fn return_data(self, error: DesktopError) -> (DesktopError, Data) {
        // These bytes were just encoded locally. A protobuf failure is terminal.
        match self.into_data() {
            Ok(data) => (error, data),
            Err(error) => (error, Data::Close),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_drains_the_bounded_prefix_before_later_sends() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sender = DesktopSender::new(tx);
        for display in 0..PREFIX_SLOTS {
            assert!(sender.try_send(Data::ResetDecoder(Some(display))).is_ok());
        }
        assert!(matches!(
            sender.try_send(Data::ResetDecoder(Some(PREFIX_SLOTS))),
            Err((DesktopError::Credit(ReserveError::Full), _))
        ));
        assert!(rx.try_recv().is_err());
        sender.select_base().unwrap();
        sender.send(Data::ResetDecoder(Some(PREFIX_SLOTS))).unwrap();
        for display in 0..=PREFIX_SLOTS {
            assert!(
                matches!(rx.try_recv().unwrap(), Data::ResetDecoder(Some(actual)) if actual == display)
            );
        }
    }

    #[test]
    fn local_close_bypasses_a_byte_saturated_prefix() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sender = DesktopSender::new(tx);
        let command = || {
            Data::Login((
                String::with_capacity(PREFIX_BYTES / 2),
                String::new(),
                String::new(),
                false,
            ))
        };
        assert!(sender.try_send(command()).is_ok());
        assert!(matches!(
            sender.try_send(command()),
            Err((DesktopError::Credit(ReserveError::Full), _))
        ));
        sender.send(Data::Close).unwrap();
        assert!(sender.explicitly_closed());
        assert!(matches!(rx.try_recv(), Ok(Data::Close)));
        assert!(sender.select_base().is_err());
    }
}
