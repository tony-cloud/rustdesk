use super::*;
use crate::transport_v1::{
    admission::RecoveryHandoff,
    authority::AuthorityCheck,
    file_ingress::{Command, FileIngress, SendFailure},
    file_scope::PeerRecord,
    recovery::{guarded_file, Recovery, Terminal},
    viewer_file_io::{Finished, ViewerFiles},
    viewer_file_work::{check_upload, Ready},
};
use hbb_common::{
    anyhow::{anyhow, bail, ensure},
    protobuf::Message as _,
    ResultType,
};

enum Event {
    Command(Command, bool),
    Message(Message),
    WriteError(i32, String),
}

fn staged_job(message: &Message) -> Option<i32> {
    match message.union.as_ref()? {
        message::Union::FileAction(action) => match action.union.as_ref()? {
            file_action::Union::SendConfirm(r) => Some(r.id),
            _ => None,
        },
        message::Union::FileResponse(response) => match response.union.as_ref()? {
            file_response::Union::Digest(r) => Some(r.id),
            file_response::Union::Block(r) => Some(r.id),
            file_response::Union::Dir(r) => Some(r.id),
            file_response::Union::Done(r) => Some(r.id),
            _ => None,
        },
        _ => None,
    }
}

async fn drive_while_handling(recovery: &mut Option<Recovery>) -> ResultType<bool> {
    let Some(recovery) = recovery else {
        return std::future::pending().await;
    };
    loop {
        recovery.wake().await;
        recovery.drive()?;
    }
}

pub(super) struct FileEffect {
    authority: AuthorityCheck,
    ingress: std::sync::Arc<FileIngress>,
}

impl FileEffect {
    pub(super) fn current(&self, id: i32) -> bool {
        self.authority.current().is_some() && self.ingress.job_current(id)
    }

    pub(super) fn submit<T>(
        &self,
        id: i32,
        submit: impl FnOnce() -> ResultType<T>,
    ) -> ResultType<T> {
        self.authority
            .with_current(|_| {
                ensure!(self.ingress.job_current(id), "File job ended");
                submit()
            })
            .ok_or(Terminal::Revoked)?
    }

    pub(super) async fn confirm(
        &self,
        job: &mut fs::TransferJob,
        request: &FileTransferSendConfirmRequest,
    ) -> bool {
        let id = job.id();
        guarded_file(
            Some(&self.authority),
            || self.ingress.job_current(id),
            async {
                job.confirm(request).await;
                Ok(())
            },
        )
        .await
        .is_ok()
            && self.current(id)
    }
}

impl<T: InvokeUiSession> Remote<T> {
    pub(super) fn file_publication_current(&self) -> bool {
        self.file_io.as_ref().map_or(true, |files| {
            !files.recovering() || files.check_current().is_ok()
        })
    }

    pub(super) fn file_effect(&self) -> Option<FileEffect> {
        Some(FileEffect {
            authority: self.file_io.as_ref()?.authority()?,
            ingress: self.sender.file_gate()?.clone(),
        })
    }

    pub(super) fn submit_file_effect<T>(
        &self,
        id: i32,
        submit: impl FnOnce() -> ResultType<T>,
    ) -> ResultType<T> {
        match self.file_effect() {
            Some(effect) => effect.submit(id, submit),
            None => submit(),
        }
    }

    pub(super) fn requires_file_admission(&self, peer: &Stream) -> bool {
        SessionDataSender::FILE_WRITER_ENABLED
            && self.sender.file_gate().is_some()
            && peer.quic_control().is_some()
    }

    pub(super) async fn drain_file_leg(peer: &Stream) {
        if let Some(leg) = peer.quic_control() {
            // The viewer runtime stops polling Quinn as soon as the I/O thread returns.
            leg.drain_closed(Duration::from_millis(250)).await;
        }
    }

    #[cfg(test)]
    pub(super) async fn run_file_loop(&mut self, round: u32, peer: &mut Stream) -> ResultType<()> {
        let close = self
            .handler
            .connection_round_state
            .lock()
            .unwrap()
            .transport_v1_close_for(round)
            .ok_or_else(|| anyhow!("File session round ended"))?;
        let recovery = self.take_file_recovery(round, &close, peer)?;
        self.run_file_loop_on(round, peer, close, recovery).await
    }

    pub(super) fn take_file_recovery(
        &self,
        round: u32,
        close: &tokio::sync::watch::Receiver<bool>,
        peer: &Stream,
    ) -> ResultType<Option<RecoveryHandoff>> {
        self.handler
            .connection_round_state
            .lock()
            .unwrap()
            .take_transport_v1_recovery(round, close, peer)
    }

    pub(super) async fn run_file_loop_on(
        &mut self,
        round: u32,
        peer: &mut Stream,
        mut round_close: tokio::sync::watch::Receiver<bool>,
        recovery: Option<RecoveryHandoff>,
    ) -> ResultType<()> {
        let ingress = self
            .sender
            .file_gate()
            .ok_or_else(|| anyhow!("Missing file round sender"))?
            .clone();
        let leg = peer
            .quic_control()
            .ok_or_else(|| anyhow!("Missing file leg"))?
            .clone();
        if !self
            .handler
            .connection_round_state
            .lock()
            .unwrap()
            .matches_transport_v1_files_leg(round, leg.stable_id())
        {
            leg.close();
            return Ok(());
        }
        let (files, rejected) =
            match ViewerFiles::enter_files(peer, ingress.clone(), &mut self.receiver, recovery) {
                Ok(entered) => entered,
                Err(_) if ingress.locally_closed()? => return Ok(()),
                Err(error) => return Err(error),
            };
        self.file_io = Some(files);
        for error in rejected {
            if let SendFailure::UnsupportedJob { id, file_num } = error {
                self.handler.job_error(id, error.to_string(), file_num);
            }
        }
        let mut last_receive = Instant::now();
        let mut received = false;
        let mut status = crate::rustdesk_interval(time::interval(Duration::from_secs(1)));
        let mut task: Option<tokio::task::JoinHandle<Ready>> = None;
        let mut deferred = None;
        loop {
            let files = self
                .file_io
                .as_mut()
                .ok_or_else(|| anyhow!("File session ended"))?;
            files.end_dispatch();
            if ingress.locally_closed()?
                || !self
                    .handler
                    .connection_round_state
                    .lock()
                    .unwrap()
                    .matches_transport_v1_files_leg(round, leg.stable_id())
            {
                return files.outcome();
            }
            files.drive_recovery()?;
            if files.recovering() {
                files.commit(peer)?;
            }
            let event = if let Some(work) = ingress.take_control() {
                Event::Command(work, false)
            } else if task.is_none() && deferred.is_some() {
                let (message, permit, _) = deferred
                    .take()
                    .ok_or_else(|| anyhow!("Missing file confirmation"))?;
                files.restore_reply(permit);
                Event::Message(message)
            } else {
                if !files.recovering() {
                    files.commit(peer)?;
                }
                let writer_busy = files.writer_busy();
                let producing = task.is_some();
                tokio::select! {
                    _ = round_close.changed() => return Ok(()),
                    result = files.flushed(&mut self.read_jobs) => {
                        if result.is_err() && ingress.locally_closed()? { return files.outcome(); }
                        if result? {
                            self.update_jobs_status();
                        }
                        continue;
                    }
                    result = ingress.recv(writer_busy, producing) => {
                        let Some(work) = result? else {return Ok(())};
                        Event::Command(work, false)
                    }
                    result = async { match task.as_mut() {
                        Some(task) => task.await.map_err(hbb_common::anyhow::Error::from),
                        None => std::future::pending().await,
                    }} => {
                        task = None;
                        if let Some(w) = files.producing.as_ref() {
                            if (!w.current() || !ingress.job_current(w.id)) && deferred.as_ref().is_some_and(|(_, _, id)| *id == w.id) {
                                deferred = None;
                            }
                        }
                        match files.finish(result?, &mut self.read_jobs, &mut self.write_jobs)? {
                            Finished::Command(command) => Event::Command(command, true),
                            Finished::WriteError(id, error) => Event::WriteError(id, error),
                            Finished::Idle => { self.update_jobs_status(); continue; }
                        }
                    }
                    incoming = peer.next(), if deferred.is_none() => {
                        if ingress.locally_closed()? { return files.outcome(); }
                        let bytes = incoming.ok_or_else(|| anyhow!("File session closed by peer"))??;
                        if !files.needs_dispatch(&bytes)? {
                            last_receive = Instant::now();
                            continue;
                        }
                        let message = Message::parse_from_bytes(&bytes)?;
                        files.drive_recovery()?;
                        if let Some(message::Union::TestDelay(delay)) = message.union.as_ref() {
                            if files.test_delay(delay)? { continue; }
                        }
                        last_receive = Instant::now();
                        match files.begin_peer(&message)? {
                            PeerRecord::Ignore => continue,
                            PeerRecord::Reject => bail!("Unexpected message on a file session"),
                            PeerRecord::Dispatch => {}
                        }
                        if !received {received = true; self.handler.update_received(true);}
                        self.data_count.fetch_add(bytes.len(), Ordering::Relaxed);
                        if producing {
                            if let Some(id) = staged_job(&message) {
                                // This frame occupies the inbound scratch slot until storage makes progress.
                                deferred = Some((message, files.take_reply(), id));
                                continue;
                            }
                        }
                        Event::Message(message)
                    }
                    _ = self.timer.tick(), if !producing => {
                        if !self.read_jobs.is_empty() {task = files.start_read(&mut self.read_jobs)?;}
                        else {self.timer = crate::rustdesk_interval(time::interval_at(Instant::now() + SEC30, SEC30));}
                        continue
                    }
                    _ = status.tick() => {
                        ensure!(files.recovering() || last_receive.elapsed() < SEC30, "File session timed out");
                        let bytes = self.data_count.swap(0, Ordering::Relaxed);
                        self.handler.update_quality_status(QualityStatus {
                            speed: Some(format!("{:.2}kB/s", bytes as f32 / 1024.0)), ..Default::default()
                        });
                        continue
                    }
                }
            };
            files.drive_recovery()?;
            let mut recovery = files.recovery.take();
            let handle = async {
                let files = self
                    .file_io
                    .as_mut()
                    .ok_or_else(|| anyhow!("File session ended"))?;
                match event {
                    Event::WriteError(id, error) => {
                        if deferred
                            .as_ref()
                            .is_some_and(|(_, _, staged)| *staged == id)
                        {
                            deferred = None;
                        }
                        self.cancel_transfer_job(id, peer).await;
                        self.handle_job_status(id, -1, Some(error));
                        Ok(true)
                    }
                    Event::Command(work, prepared) => {
                        if let Data::CancelJob(id) = &work.data {
                            if deferred.as_ref().is_some_and(|(_, _, staged)| id == staged) {
                                deferred = None;
                            }
                        }
                        if let Data::SendFiles((id, ..)) | Data::AddJob((id, ..)) = &work.data {
                            ensure!(
                                fs::get_job_immutable(*id, &self.read_jobs).is_none()
                                    && fs::get_job_immutable(*id, &self.write_jobs).is_none(),
                                "A transfer job already uses this ID"
                            );
                        }
                        if !prepared {
                            let scan = match &work.data {
                                Data::SendFiles((id, _, _, _, _, _, false))
                                | Data::AddJob((id, _, _, _, _, _, false))
                                | Data::RemoveDirAll((id, _, false, _)) => Some(*id),
                                _ => None,
                            };
                            if let Some(id) = scan {
                                let overwrite = can_enable_overwrite_detection(
                                    self.handler.lc.read().unwrap().version,
                                );
                                task = Some(files.start_scan(work, overwrite, id));
                                return Ok(true);
                            }
                        }
                        if let Data::ResumeJob((id, false)) = &work.data {
                            if let Some(job) = fs::get_job_immutable(*id, &self.read_jobs) {
                                if let Err(error) = check_upload(job) {
                                    self.handle_job_status(
                                        *id,
                                        job.file_num(),
                                        Some(error.to_string()),
                                    );
                                    return Ok(true);
                                }
                            }
                        }
                        let command = files.begin_command(work)?;
                        Ok(self.handle_msg_from_ui(command, peer).await)
                    }
                    Event::Message(mut message) => {
                        if let Some(message::Union::FileResponse(response)) = message.union.as_mut()
                        {
                            if let Some(file_response::Union::Block(block)) =
                                response.union.as_mut()
                            {
                                task = files
                                    .start_write(&mut self.write_jobs, std::mem::take(block))?;
                                return Ok(true);
                            }
                        }
                        if let Some(message::Union::Misc(m)) = message.union.as_ref() {
                            if matches!(m.union.as_ref(), Some(misc::Union::PermissionInfo(info))
                                if info.permission.enum_value() == Ok(permission_info::Permission::File) && !info.enabled)
                            {
                                ingress.close();
                                *self.handler.server_file_transfer_enabled.write().unwrap() = false;
                                self.handler.set_permission("file", false);
                                bail!("File transfer permission was revoked");
                            }
                        }
                        if files.authorized() {
                            if let Some(message::Union::TestDelay(t)) = message.union.as_ref() {
                                if !t.from_client {
                                    self.handler.update_quality_status(QualityStatus {
                                        delay: Some(t.last_delay as _),
                                        target_bitrate: Some(t.target_bitrate as _),
                                        ..Default::default()
                                    });
                                    files.offer(message)?;
                                }
                                return Ok(true);
                            }
                        }
                        Ok(self.handle_peer_message(message, peer).await)
                    }
                }
            };
            let keep: ResultType<bool> = tokio::select! {
                biased;
                _ = round_close.changed() => return Ok(()),
                _ = leg.closed() => { if ingress.locally_closed()? { return Ok(()) } bail!("File session closed") }
                result = drive_while_handling(&mut recovery) => result,
                result = handle => result,
            };
            if let Some(recovery) = recovery {
                if let Some(files) = &mut self.file_io {
                    files.recovery = Some(recovery);
                }
            }
            if !keep? {
                break;
            }
        }
        self.file_io
            .as_mut()
            .ok_or_else(|| anyhow!("File session ended"))?
            .outcome()
    }
}

#[cfg(all(
    test,
    feature = "flutter",
    any(windows, target_os = "macos", target_os = "linux")
))]
mod tests {
    use super::*;
    use crate::{flutter::FlutterHandler, transport_v1::session::tests::secured_pair};

    struct TestPeer(String);
    impl Drop for TestPeer {
        fn drop(&mut self) {
            hbb_common::config::PeerConfig::remove(&self.0);
        }
    }

    struct Download(std::path::PathBuf);
    impl Drop for Download {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn verified_file_loop_releases_the_queued_request_only_after_login() {
        time::timeout(Duration::from_secs(5), async {
            let mut pair = secured_pair().await;
            let (tx, rx) = mpsc::unbounded_channel();
            let sender = SessionDataSender::candidate(tx);
            let handler = Session::<FlutterHandler>::default();
            let id = TestPeer(format!("file-loop-{}", uuid::Uuid::new_v4()));
            handler.lc.write().unwrap().id = id.0.clone();
            handler.lc.write().unwrap().conn_type = ConnType::FILE_TRANSFER;
            *handler.sender.write().unwrap() = Some(sender.clone());
            let round = {
                let mut state = handler.connection_round_state.lock().unwrap();
                let round = state.new_round();
                let _setup = state.transport_v1_close_for(round).unwrap();
                assert!(state.try_begin_transport_v1_commit(round));
                assert!(state.bind_transport_v1_files_leg(
                    round,
                    pair.client.quic_control().unwrap().stable_id()
                ));
                state.set_connected();
                round
            };
            let mut remote = Remote::new(handler, rx, sender.clone());
            remote.round = round;
            let mut action = FileAction::new();
            action.set_read_dir(ReadDir {
                path: "wanted".to_owned(),
                ..Default::default()
            });
            let mut request = Message::new();
            request.set_file_action(action);
            sender.send(Data::Message(request.clone())).unwrap();
            let (result, ()) = tokio::join!(remote.run_file_loop(round, &mut pair.client), async {
                assert!(time::timeout(Duration::from_millis(50), pair.peer.next())
                    .await
                    .is_err());
                let mut login = LoginResponse::new();
                login.set_peer_info(PeerInfo {
                    username: "file-user".into(),
                    platform: "Linux".into(),
                    version: "1.5.0".into(),
                    ..Default::default()
                });
                let mut success = Message::new();
                success.set_login_response(login);
                pair.peer.send(&success).await.unwrap();
                let received = pair.peer.next().await.unwrap().unwrap();
                assert_eq!(Message::parse_from_bytes(&received).unwrap(), request);
                let dir = Download(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
                std::fs::create_dir(&dir.0).unwrap();
                let dest = dir.0.join("received");
                sender
                    .send(Data::SendFiles((
                        11,
                        0,
                        "source".to_owned(),
                        dest.to_str().unwrap().to_owned(),
                        0,
                        false,
                        true,
                    )))
                    .unwrap();
                let request =
                    Message::parse_from_bytes(&pair.peer.next().await.unwrap().unwrap()).unwrap();
                assert!(
                    matches!(request.union.as_ref(), Some(message::Union::FileAction(a))
                    if matches!(a.union.as_ref(), Some(file_action::Union::Send(r)) if r.id == 11))
                );
                pair.peer
                    .send(&fs::new_dir(
                        11,
                        "source".into(),
                        vec![FileEntry {
                            size: 3,
                            ..Default::default()
                        }],
                    ))
                    .await
                    .unwrap();
                for byte in b"abc" {
                    pair.peer
                        .send(&fs::new_block(FileTransferBlock {
                            id: 11,
                            data: vec![*byte].into(),
                            ..Default::default()
                        }))
                        .await
                        .unwrap();
                }
                pair.peer.send(&fs::new_done(11, 0)).await.unwrap();
                // File completion renames the staging file to its selected destination.
                while !dest.exists() {
                    time::sleep(Duration::from_millis(5)).await;
                }
                assert_eq!(std::fs::read(dest).unwrap(), b"abc");
                sender.send(Data::Close).unwrap();
            });
            result.unwrap();
            assert!(pair.client.quic_control().unwrap().is_closed());
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn cancelled_download_retires_its_late_write_and_saved_job() {
        time::timeout(Duration::from_secs(5), async {
            let mut pair = secured_pair().await;
            let (tx, rx) = mpsc::unbounded_channel();
            let sender = SessionDataSender::candidate(tx);
            let gate = sender.file_gate().unwrap().clone();
            let handler = Session::<FlutterHandler>::default();
            let id = TestPeer(format!("file-cancel-{}", uuid::Uuid::new_v4()));
            handler.lc.write().unwrap().id = id.0.clone();
            handler.lc.write().unwrap().conn_type = ConnType::FILE_TRANSFER;
            let mut remote = Remote::new(handler, rx, sender.clone());
            let (mut files, _) =
                ViewerFiles::enter(&mut pair.client, gate.clone(), &mut remote.receiver).unwrap();
            files.promote(&mut pair.client).unwrap();
            remote.is_connected = true;
            let dir = Download(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
            std::fs::create_dir(&dir.0).unwrap();
            let mut job = fs::TransferJob::new_write(
                9,
                fs::JobType::Generic,
                "source".into(),
                fs::DataSource::FilePath(dir.0.join("received")),
                0,
                false,
                true,
                false,
            );
            job.set_files(vec![FileEntry {
                size: 3,
                ..Default::default()
            }])
            .unwrap();
            remote.write_jobs.push(job);
            let block = FileTransferBlock {
                id: 9,
                data: b"abc".to_vec().into(),
                ..Default::default()
            };
            assert_eq!(
                files.begin_peer(&fs::new_block(block.clone())).unwrap(),
                PeerRecord::Dispatch
            );
            let worker = files
                .start_write(&mut remote.write_jobs, block)
                .unwrap()
                .unwrap();
            remote.file_io = Some(files);
            // Hold the completed step until after cancel, just as a ready JoinHandle can
            // lose the select race to an already-admitted control.
            let completed = worker.await.unwrap();
            let partial = dir.0.join("received.download");
            assert_eq!(std::fs::read(&partial).unwrap(), b"abc");
            assert!(remote.sync_jobs_status_to_local().await);
            let saved = remote.handler.load_config().transfer;
            assert_eq!(saved.write_jobs.len(), 1);
            assert!(saved.read_jobs.is_empty());

            sender.send(Data::CancelJob(9)).unwrap();
            let command = gate.take_control().unwrap();
            let command = remote
                .file_io
                .as_mut()
                .unwrap()
                .begin_command(command)
                .unwrap();
            assert!(remote.handle_msg_from_ui(command, &mut pair.client).await);
            assert!(remote.sync_jobs_status_to_local().await);
            assert!(remote.handler.load_config().transfer.write_jobs.is_empty());
            assert!(matches!(
                remote
                    .file_io
                    .as_mut()
                    .unwrap()
                    .finish(completed, &mut remote.read_jobs, &mut remote.write_jobs)
                    .unwrap(),
                Finished::Idle
            ));
            assert!(remote.write_jobs.is_empty());
            assert!(!partial.exists());
        })
        .await
        .unwrap();
    }
}
