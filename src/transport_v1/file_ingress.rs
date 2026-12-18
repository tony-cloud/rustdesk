use super::{
    desktop_io::DesktopError,
    desktop_sender::DesktopSender,
    file_scope::{local_command, LocalCommand, Phase},
    recovery::FileStop,
    session::{RecordBudget, RecordClass, RecordPermit, ReserveError},
    viewer_file_io::{METADATA_BYTES, SCAN_RETAINED_BYTES},
};
use crate::client::Data;
use base::message_proto::{file_action, message};
use hbb_common::{
    anyhow::anyhow,
    protobuf::Message as _,
    thiserror,
    tokio::sync::{mpsc, Notify},
    transport_v1::quic::LegControl,
    ResultType, Stream,
};
use std::{
    collections::VecDeque,
    mem,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
};

/// Each file candidate keeps this gate from publication through round retirement.
#[derive(Clone)]
pub struct SessionDataSender {
    direct: mpsc::UnboundedSender<Data>,
    gate: Option<Arc<FileIngress>>,
    desktop: Option<Arc<DesktopSender>>,
}

impl From<mpsc::UnboundedSender<Data>> for SessionDataSender {
    fn from(direct: mpsc::UnboundedSender<Data>) -> Self {
        Self {
            direct,
            gate: None,
            desktop: None,
        }
    }
}

pub(crate) struct FileIngress {
    state: Mutex<State>,
    recovery: OnceLock<FileStop>,
    local_close: AtomicBool,
    wake: Notify,
}

enum State {
    Selecting,
    Admitted(Active),
    Closed(Option<SendFailure>),
}

struct Active {
    phase: Phase,
    budget: RecordBudget,
    leg: LegControl,
    files: VecDeque<Command>,
    controls: VecDeque<Command>,
}

pub(crate) struct Command {
    pub(crate) data: Data,
    pub(crate) permit: RecordPermit,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(crate) enum SendFailure {
    #[error("File session is closed")]
    Closed,
    #[error("Unsupported file job type")]
    UnsupportedJob { id: i32, file_num: i32 },
    #[error("Command is unavailable in a file session")]
    Unsupported,
    #[error(transparent)]
    Budget(#[from] ReserveError),
    #[error(transparent)]
    Desktop(#[from] DesktopError),
}

impl SessionDataSender {
    pub(crate) fn candidate(direct: mpsc::UnboundedSender<Data>) -> Self {
        Self {
            direct,
            gate: Some(Arc::new(FileIngress {
                state: Mutex::new(State::Selecting),
                recovery: OnceLock::new(),
                local_close: AtomicBool::new(false),
                wake: Notify::new(),
            })),
            desktop: None,
        }
    }

    pub(crate) fn desktop_candidate(direct: mpsc::UnboundedSender<Data>) -> Self {
        Self {
            desktop: Some(Arc::new(DesktopSender::new(direct.clone()))),
            direct,
            gate: None,
        }
    }

    pub(crate) fn desktop_gate(&self) -> Option<&Arc<DesktopSender>> {
        self.desktop.as_ref()
    }

    pub(crate) fn file_gate(&self) -> Option<&Arc<FileIngress>> {
        self.gate.as_ref()
    }

    pub(crate) fn desktop_sender(&self) -> Option<mpsc::UnboundedSender<Data>> {
        if let Some(desktop) = &self.desktop {
            return desktop.base_sender();
        }
        self.gate.is_none().then(|| self.direct.clone())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn defer_voice_setup(&self) -> bool {
        self.gate.is_some() || self.desktop.is_some()
    }

    pub(crate) async fn closed(&self) {
        if let Some(desktop) = &self.desktop {
            return desktop.closed().await;
        }
        self.direct.closed().await;
    }

    pub(crate) fn send(&self, data: Data) -> Result<(), SendFailure> {
        if let Some(desktop) = &self.desktop {
            return desktop.send(data).map_err(Into::into);
        }
        let Some(gate) = self.gate.as_ref() else {
            return self.direct.send(data).map_err(|_| SendFailure::Closed);
        };
        if matches!(&data, Data::Close) {
            if let Some(stop) = gate.recovery.get() {
                gate.local_close.store(true, Ordering::Release);
                stop.retire();
                gate.close();
                return Ok(());
            }
        }
        let mut state = gate.state.lock().unwrap();
        if matches!(&data, Data::Close) && gate.recovery.get().is_some() {
            drop(state);
            gate.local_close.store(true, Ordering::Release);
            gate.close();
            return Ok(());
        }
        match &mut *state {
            State::Selecting => self.direct.send(data).map_err(|_| SendFailure::Closed),
            State::Closed(_) => Err(SendFailure::Closed),
            State::Admitted(active) => {
                let result = active.admit(data);
                match result {
                    Ok(true) => {
                        active.leg.close();
                        *state = State::Closed(None);
                    }
                    Err(error @ SendFailure::Budget(_)) => {
                        active.leg.close();
                        *state = State::Closed(Some(error));
                        drop(state);
                        if let Some(stop) = gate.recovery.get() {
                            stop.retire();
                        }
                        gate.wake.notify_one();
                        return Err(error);
                    }
                    _ => {}
                }
                gate.wake.notify_one();
                result.map(|_| ())
            }
        }
    }
}

impl FileIngress {
    pub(crate) fn explicitly_closed(&self) -> bool {
        self.local_close.load(Ordering::Acquire)
    }

    pub(crate) fn locally_closed(&self) -> Result<bool, SendFailure> {
        if self.explicitly_closed() {
            return Ok(true);
        }
        match &*self.state.lock().unwrap() {
            State::Closed(Some(error)) => Err(*error),
            State::Closed(None) => Ok(true),
            _ => Ok(false),
        }
    }

    pub(crate) fn enter(
        &self,
        stream: &Stream,
        old: &mut mpsc::UnboundedReceiver<Data>,
    ) -> ResultType<(RecordBudget, Vec<SendFailure>)> {
        self.enter_files(stream, old, None)
    }

    pub(crate) fn enter_files(
        &self,
        stream: &Stream,
        old: &mut mpsc::UnboundedReceiver<Data>,
        recovery: Option<FileStop>,
    ) -> ResultType<(RecordBudget, Vec<SendFailure>)> {
        let budget = RecordBudget::for_files(stream, recovery.is_some())?;
        let leg = stream
            .quic_control()
            .ok_or_else(|| anyhow!("Missing verified file leg"))?
            .clone();
        let (_, empty) = mpsc::unbounded_channel();
        let mut old = mem::replace(old, empty);
        let mut state = self.state.lock().unwrap();
        if !matches!(*state, State::Selecting) || self.local_close.load(Ordering::Acquire) {
            return Err(SendFailure::Closed.into());
        }
        if let Some(stop) = recovery {
            let _ = self.recovery.set(stop);
        }
        old.close();
        // Both queues are charged before the first command may be dispatched.
        let mut active = Active {
            phase: Phase::Login,
            budget: budget.clone(),
            leg,
            files: VecDeque::new(),
            controls: VecDeque::new(),
        };
        let mut rejected = Vec::new();
        let mut transfer = || -> Result<bool, SendFailure> {
            if old.len() > 64 + 8 {
                return Err(ReserveError::Full.into());
            }
            while let Ok(data) = old.try_recv() {
                match active.admit(data) {
                    Ok(true) => return Ok(true),
                    Err(err @ SendFailure::UnsupportedJob { .. }) => rejected.push(err),
                    Ok(false) | Err(SendFailure::Unsupported) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(false)
        };
        match transfer() {
            Ok(false) => *state = State::Admitted(active),
            result => {
                active.leg.close();
                let error = result.err();
                *state = State::Closed(error);
                return Err(error.unwrap_or(SendFailure::Closed).into());
            }
        }
        Ok((budget, rejected))
    }

    pub(crate) fn authorize(&self) -> Result<(), SendFailure> {
        let mut state = self.state.lock().unwrap();
        let State::Admitted(active) = &mut *state else {
            return Err(SendFailure::Closed);
        };
        active.budget.check_open()?;
        active.phase = Phase::Authorized;
        active
            .controls
            .retain(|work| local_command(Phase::Authorized, &work.data) != LocalCommand::Ignore);
        self.wake.notify_one();
        Ok(())
    }

    pub(crate) fn take_control(&self) -> Option<Command> {
        match &mut *self.state.lock().unwrap() {
            State::Admitted(active) => active.controls.pop_front(),
            _ => None,
        }
    }

    pub(crate) async fn recv(
        &self,
        writer_busy: bool,
        producing: bool,
    ) -> Result<Option<Command>, SendFailure> {
        loop {
            {
                let mut state = self.state.lock().unwrap();
                match &mut *state {
                    State::Admitted(active) => {
                        if let Some(work) = active.controls.pop_front() {
                            return Ok(Some(work));
                        }
                        if !producing && active.phase == Phase::Authorized {
                            if let Some(work) = active.files.front_mut() {
                                match work.prepare() {
                                    Ok(()) => return Ok(active.files.pop_front()),
                                    Err(ReserveError::Full) if writer_busy => {}
                                    Err(error) => return Err(error.into()),
                                }
                            }
                        }
                    }
                    State::Closed(Some(error)) => return Err(*error),
                    State::Closed(None) => return Ok(None),
                    State::Selecting => {}
                }
            }
            self.wake.notified().await;
        }
    }

    pub(crate) fn job_current(&self, id: i32) -> bool {
        let state = self.state.lock().unwrap();
        matches!(&*state, State::Admitted(active) if !active.leg.is_closed() && !active.controls.iter().any(|work| matches!(&work.data, Data::CancelJob(n) if *n == id)))
    }

    pub(crate) fn close(&self) {
        if let Some(stop) = self.recovery.get() {
            stop.retire();
        }
        let mut state = self.state.lock().unwrap();
        if let State::Admitted(active) = &*state {
            active.leg.close();
        }
        if !matches!(*state, State::Closed(_)) {
            *state = State::Closed(None);
        }
        self.wake.notify_one();
    }
}

impl Active {
    fn admit(&mut self, data: Data) -> Result<bool, SendFailure> {
        self.budget.check_open()?;
        let action = local_command(self.phase, &data);
        let class = match action {
            LocalCommand::Close => return Ok(true),
            LocalCommand::Ignore => return Ok(false),
            LocalCommand::Reject => {
                return Err(match data {
                    Data::AddJob((id, _, _, _, file_num, _, _))
                    | Data::SendFiles((id, _, _, _, file_num, _, _)) => {
                        SendFailure::UnsupportedJob { id, file_num }
                    }
                    _ => SendFailure::Unsupported,
                })
            }
            LocalCommand::Cancel(_) | LocalCommand::Login => RecordClass::Control,
            LocalCommand::File => RecordClass::Ordinary,
        };
        if let LocalCommand::Cancel(id) = action {
            self.files
                .retain(|work| command_job(&work.data) != Some(id));
            if self.phase == Phase::Login {
                // No file request can have reached this peer yet.
                return Ok(false);
            }
        }
        let (retained, plaintext) = bounds(&data)?;
        let permit = self.budget.try_reserve(class, retained, plaintext)?;
        let command = Command { data, permit };
        match class {
            RecordClass::Control => self.controls.push_back(command),
            RecordClass::Ordinary => self.files.push_back(command),
            RecordClass::Recovery => return Err(SendFailure::Unsupported),
        }
        Ok(false)
    }
}

impl Command {
    fn prepare(&mut self) -> Result<(), ReserveError> {
        let workspace = match &self.data {
            Data::SendFiles((_, _, _, _, _, _, false))
            | Data::AddJob((_, _, _, _, _, _, false))
            | Data::RemoveDirAll((_, _, false, _))
            | Data::ResumeJob(_) => SCAN_RETAINED_BYTES + 2 * METADATA_BYTES,
            _ => return Ok(()),
        };
        let (descriptor, _) = bounds(&self.data)?;
        let retained = descriptor
            .checked_add(workspace)
            .ok_or(ReserveError::TooLarge)?;
        self.permit.expand_ordinary(retained, METADATA_BYTES)
    }
}

fn command_job(command: &Data) -> Option<i32> {
    match command {
        Data::AddJob((id, ..))
        | Data::SendFiles((id, ..))
        | Data::ResumeJob((id, _))
        | Data::SetConfirmOverrideFile((id, ..))
        | Data::SetNoConfirm(id)
        | Data::ConfirmDeleteFiles((id, _))
        | Data::RemoveFile((id, ..))
        | Data::RemoveDir((id, _))
        | Data::RemoveDirAll((id, ..)) => Some(*id),
        _ => None,
    }
}

fn bounds(command: &Data) -> Result<(usize, usize), ReserveError> {
    let mut retained = mem::size_of::<Command>();
    let mut add = |n| -> Result<(), ReserveError> {
        retained = retained.checked_add(n).ok_or(ReserveError::TooLarge)?;
        Ok(())
    };
    let mut plaintext = 0;
    match command {
        Data::Login((user, os_password, password, _)) => {
            add(user.capacity())?;
            add(os_password.capacity())?;
            add(password.capacity())?;
        }
        Data::AddJob((_, _, path, to, ..))
        | Data::SendFiles((_, _, path, to, ..))
        | Data::RenameFile((_, path, to, _)) => {
            add(path.capacity())?;
            add(to.capacity())?;
        }
        Data::RemoveDirAll((_, path, ..))
        | Data::RemoveDir((_, path))
        | Data::RemoveFile((_, path, ..))
        | Data::CreateDir((_, path, _)) => add(path.capacity())?,
        Data::Message(m) => {
            plaintext = usize::try_from(m.compute_size()).map_err(|_| ReserveError::TooLarge)?;
            add(plaintext)?;
            let text = match m.union.as_ref() {
                Some(message::Union::Auth2fa(auth)) => Some(&auth.code),
                Some(message::Union::FileAction(action)) => match action.union.as_ref() {
                    Some(file_action::Union::ReadDir(r)) => Some(&r.path),
                    Some(file_action::Union::ReadEmptyDirs(r)) => Some(&r.path),
                    _ => None,
                },
                _ => None,
            };
            if let Some(text) = text {
                add(text.capacity() - text.len())?;
            }
        }
        _ => {}
    }
    match command {
        Data::SendFiles((_, _, path, ..))
        | Data::RemoveDirAll((_, path, ..))
        | Data::RemoveDir((_, path))
        | Data::RemoveFile((_, path, ..))
        | Data::CreateDir((_, path, _)) => {
            plaintext = path.len().checked_add(64).ok_or(ReserveError::TooLarge)?;
        }
        Data::RenameFile((_, path, name, _)) => {
            plaintext = path
                .len()
                .checked_add(name.len())
                .and_then(|n| n.checked_add(64))
                .ok_or(ReserveError::TooLarge)?;
        }
        Data::CancelJob(_) | Data::SetConfirmOverrideFile(_) => plaintext = 64,
        _ => {}
    }
    Ok((retained, plaintext))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport_v1::session::tests::secured_pair;
    use hbb_common::tokio::{self, time::timeout};
    use std::time::Duration;

    const DEADLINE: Duration = Duration::from_secs(5);
    const BLOCKED: Duration = Duration::from_millis(100);
    const CLOSE_DEADLINE: Duration = Duration::from_millis(250);

    #[test]
    fn file_candidate_on_base_keeps_ui_commands_in_fifo_order() {
        let (tx, mut receiver) = mpsc::unbounded_channel();
        let sender = SessionDataSender::candidate(tx);
        sender.send(Data::ResumeJob((7, false))).unwrap();
        sender
            .send(Data::Login(("u".into(), String::new(), String::new(), false)))
            .unwrap();
        sender.send(Data::Close).unwrap();

        assert!(matches!(
            receiver.try_recv(),
            Ok(Data::ResumeJob((7, false)))
        ));
        assert!(matches!(receiver.try_recv(), Ok(Data::Login(_))));
        assert!(matches!(receiver.try_recv(), Ok(Data::Close)));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn file_round_holds_commands_until_login_and_closes_without_output_credit() {
        timeout(DEADLINE, async {
            let pair = secured_pair().await;
            let client = &pair.client;
            let (tx, mut old) = mpsc::unbounded_channel();
            let sender = SessionDataSender::candidate(tx);
            let pinned = sender.clone();
            let gate = sender.file_gate().unwrap();
            pinned.send(Data::ResumeJob((7, false))).unwrap();
            let (budget, _) = gate.enter(client, &mut old).unwrap();
            sender.send(Data::ResumeJob((8, false))).unwrap();
            pinned.send(Data::Login(("u".into(), String::new(), String::new(), false))).unwrap();
            assert!(matches!(gate.recv(false, false).await.unwrap().unwrap().data, Data::Login(_)));
            assert!(timeout(BLOCKED, gate.recv(false, false)).await.is_err());
            gate.authorize().unwrap();
            for expected in [7, 8] {
                assert!(matches!(gate.recv(false, false).await.unwrap().unwrap().data, Data::ResumeJob((id, _)) if id == expected));
            }
            let _credit = budget.try_reserve(RecordClass::Ordinary, 8 * 1024 * 1024, 1).unwrap();
            pinned.send(Data::Close).unwrap();
            assert!(timeout(CLOSE_DEADLINE, gate.recv(false, false)).await.unwrap().unwrap().is_none());
            assert!(budget.check_open().is_err());
            assert!(sender.send(Data::ResumeJob((9, false))).is_err());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn file_round_rejects_an_oversized_preselection_prefix_atomically() {
        timeout(DEADLINE, async {
            let pair = secured_pair().await;
            let client = &pair.client;
            let (tx, mut old) = mpsc::unbounded_channel();
            let sender = SessionDataSender::candidate(tx);
            let gate = sender.file_gate().unwrap();
            for id in 0..65 {
                sender.send(Data::ResumeJob((id, false))).unwrap();
            }
            assert!(gate.enter(client, &mut old).is_err());
            assert!(gate.recv(false, false).await.is_err());
            assert!(client.quic_control().unwrap().is_closed());
        })
        .await
        .unwrap();
    }
}
