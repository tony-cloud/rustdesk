use super::*;

#[derive(Default)]
pub(super) struct WindowedReads {
    pub(super) login_ready: bool,
    advertised: bool,
    last_id: i32,
    #[cfg(windows)]
    pub(super) cm_ready: bool,
    #[cfg(any(windows, test))]
    delegated: Option<(i32, DelegatedRead)>,
}

#[cfg(any(windows, test))]
enum DelegatedRead {
    Opening,
    Sending(fs::ReadWindow),
    Stopping,
}

impl Connection<'_> {
    pub(super) fn windowed_read_id(&self) -> Option<i32> {
        #[cfg(windows)]
        if let Some((id, _)) = &self.windowed_reads.delegated {
            return Some(*id);
        }
        self.read_jobs
            .iter()
            .find(|job| job.read_window.is_some())
            .map(|job| job.id)
    }

    pub(super) async fn update_windowed_read_support(&mut self) {
        let enabled = self.windowed_reads.login_ready
            && self.authorized
            && self.file
            && self.file_transfer.is_some()
            && !self.one_way_file_transfer()
            && self.delayed_read_dir.is_none();
        #[cfg(windows)]
        let enabled =
            enabled && (!crate::common::need_fs_cm_send_files() || self.windowed_reads.cm_ready);
        if enabled != self.windowed_reads.advertised {
            if !enabled {
                if let Some(id) = self.windowed_read_id() {
                    self.stop_windowed_read(id).await;
                    self.send(fs::new_error(id, "File transfer unavailable", 0))
                        .await;
                }
            }
            self.advertise_windowed_read(enabled).await;
        }
    }

    async fn advertise_windowed_read(&mut self, enabled: bool) {
        self.windowed_reads.advertised = enabled;
        let mut response = FileResponse::new();
        response.set_windowed_read_supported(enabled);
        let mut msg = Message::new();
        msg.set_file_response(response);
        self.send(msg).await;
    }

    async fn send_windowed_header(
        &mut self,
        id: i32,
        path: &str,
        files: Vec<FileEntry>,
    ) -> ResultType<()> {
        self.stream
            .send(&fs::new_dir(id, path.to_owned(), files.clone()))
            .await?;
        self.post_file_audit(
            FileAuditType::RemoteSend,
            path,
            Self::get_files_for_audit(fs::JobType::Generic, files),
            json!({}),
        );
        self.file_transferred = true;
        Ok(())
    }

    pub(super) async fn open_windowed_read(
        &mut self,
        request: FileTransferSendRequest,
    ) -> ResultType<()> {
        let id = request.id;
        if !self.windowed_reads.advertised
            || !self.file
            || self.one_way_file_transfer()
            || id <= self.windowed_reads.last_id
            || self.windowed_read_id().is_some()
            || request.file_num != 0
            || request.file_type.enum_value() != Ok(file_transfer_send_request::FileType::Generic)
            || fs::get_job_immutable(id, &self.read_jobs).is_some()
            || self.cm_read_job_ids.contains(&id)
        {
            self.send(fs::new_error(id, "Windowed read unavailable", 0))
                .await;
            return Ok(());
        }
        self.windowed_reads.last_id = id;
        #[cfg(windows)]
        if crate::common::need_fs_cm_send_files() {
            self.windowed_reads.delegated = Some((id, DelegatedRead::Opening));
            self.send_windowed_command(ipc::FS::OpenWindowedRead {
                id,
                conn_id: self.inner.id(),
                path: request.path,
                include_hidden: request.include_hidden,
            })
            .await;
            return Ok(());
        }
        match fs::TransferJob::new_windowed_read(id, request.path.clone(), request.include_hidden)
            .await
        {
            Ok(mut job) => {
                self.send_windowed_header(id, &request.path, job.files().clone())
                    .await?;
                job.conn_id = self.inner.id();
                self.read_jobs.push(job);
            }
            Err(err) => self.stream.send(&fs::new_error(id, err, 0)).await?,
        }
        Ok(())
    }

    pub(super) async fn next_read_window(&mut self, request: NextReadWindow) {
        let id = request.id;
        if !self.windowed_reads.advertised || self.windowed_read_id() != Some(id) {
            return;
        }
        let granted = if let Some(job) = fs::get_job(id, &mut self.read_jobs) {
            let Some(window) = &mut job.read_window else {
                return;
            };
            window.grant(request.written_blocks)
        } else {
            #[cfg(windows)]
            {
                match &mut self.windowed_reads.delegated {
                    Some((_, DelegatedRead::Sending(window))) => {
                        window.grant(request.written_blocks)
                    }
                    Some((_, DelegatedRead::Opening)) => {
                        Err(hbb_common::anyhow::anyhow!("Read header pending"))
                    }
                    _ => return,
                }
            }
            #[cfg(not(windows))]
            return;
        };
        match granted {
            Ok(false) => {}
            Ok(true) => {
                #[cfg(windows)]
                if self.windowed_reads.delegated.is_some() {
                    self.send_windowed_command(ipc::FS::NextReadWindow {
                        id,
                        conn_id: self.inner.id(),
                        written_blocks: request.written_blocks,
                    })
                    .await;
                    return;
                }
                self.file_timer = crate::rustdesk_interval(time::interval(MILLI1));
            }
            Err(err) => {
                self.stop_windowed_read(id).await;
                self.send(fs::new_error(id, err, 0)).await;
            }
        }
    }

    pub(super) async fn stop_windowed_read(&mut self, id: i32) {
        #[cfg(windows)]
        if self.windowed_reads.delegated.is_some() {
            if self.windowed_reads.stopping(id) {
                self.send_windowed_command(ipc::FS::StopWindowedRead {
                    id,
                    conn_id: self.inner.id(),
                })
                .await;
            }
            return;
        }
        if let Some(job) = fs::remove_job(id, &mut self.read_jobs) {
            self.send_to_cm(ipc::Data::FileTransferLog((
                "transfer".to_owned(),
                fs::serialize_transfer_job(&job, false, true, ""),
            )));
        }
    }

    #[cfg(windows)]
    async fn send_windowed_command(&mut self, command: ipc::FS) {
        if self.tx_to_cm.send(ipc::Data::FS(command)).is_err() {
            self.windowed_cm_lost().await;
        }
    }

    #[cfg(windows)]
    pub(super) async fn windowed_cm_lost(&mut self) {
        self.windowed_reads.cm_ready = false;
        if let Some((id, phase)) = self.windowed_reads.delegated.take() {
            if !matches!(phase, DelegatedRead::Stopping) {
                self.send(fs::new_error(id, "File reader disconnected", 0))
                    .await;
            }
        }
        // No producer survives this socket. A replacement must answer its own probe.
        if crate::common::need_fs_cm_send_files() && self.windowed_reads.advertised {
            self.advertise_windowed_read(false).await;
        }
    }

    #[cfg(windows)]
    pub(super) async fn windowed_opened(
        &mut self,
        id: i32,
        result: Result<Vec<u8>, String>,
    ) -> ResultType<()> {
        let Some((current, phase)) = &mut self.windowed_reads.delegated else {
            return Ok(());
        };
        if *current != id {
            return Ok(());
        }
        let bytes = match result {
            Ok(bytes) if matches!(phase, DelegatedRead::Opening) => bytes,
            Ok(_) => return Ok(()),
            Err(err) => {
                let stopped = matches!(phase, DelegatedRead::Stopping);
                self.windowed_reads.delegated = None;
                if !stopped {
                    self.stream.send(&fs::new_error(id, err, 0)).await?;
                }
                return Ok(());
            }
        };
        let dir = FileDirectory::parse_from_bytes(&bytes)?;
        if dir.id != id
            || dir.entries.len() != 1
            || !dir.entries[0].name.is_empty()
            || dir.entries[0].entry_type.enum_value() != Ok(FileType::File)
        {
            bail!("Invalid windowed read header");
        }
        *phase = DelegatedRead::Sending(fs::ReadWindow::default());
        self.send_windowed_header(id, &dir.path, dir.entries).await
    }

    #[cfg(windows)]
    pub(super) async fn windowed_block(
        &mut self,
        id: i32,
        file_num: i32,
        data: bytes::Bytes,
        compressed: bool,
    ) -> ResultType<()> {
        let Some((_, DelegatedRead::Sending(window))) = &mut self.windowed_reads.delegated else {
            return Ok(());
        };
        if file_num != 0 {
            bail!("Invalid windowed read block")
        }
        if !data.is_empty() {
            window.charge()?;
        }
        self.stream
            .send(&fs::new_block(FileTransferBlock {
                id,
                file_num,
                data,
                compressed,
                ..Default::default()
            }))
            .await?;
        Ok(())
    }
}

#[cfg(any(windows, test))]
impl WindowedReads {
    fn stopping(&mut self, id: i32) -> bool {
        if let Some((current, phase)) = &mut self.delegated {
            if *current == id && !matches!(phase, DelegatedRead::Stopping) {
                *phase = DelegatedRead::Stopping;
                return true;
            }
        }
        false
    }

    pub(super) fn owns_delegated_read(&self, id: i32) -> bool {
        self.delegated
            .as_ref()
            .is_some_and(|(current, _)| *current == id)
    }

    pub(super) fn finish_windowed_read(&mut self, id: i32, stopped: bool) -> bool {
        let Some((current, phase)) = &self.delegated else {
            return false;
        };
        if *current != id
            || (stopped && !matches!(phase, DelegatedRead::Stopping))
            || (!stopped && matches!(phase, DelegatedRead::Opening))
        {
            return false;
        }
        let notify_peer = matches!(phase, DelegatedRead::Sending(_));
        self.delegated = None;
        notify_peer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windowed_read_cancel_reserves_the_slot_until_its_ordered_fence() {
        let mut reads = WindowedReads::default();
        reads.delegated = Some((7, DelegatedRead::Opening));
        assert!(!reads.finish_windowed_read(7, false));
        reads.delegated = Some((7, DelegatedRead::Sending(fs::ReadWindow::default())));
        assert!(!reads.finish_windowed_read(7, true));
        assert!(reads.stopping(7));
        assert!(!reads.stopping(7));
        assert!(!reads.finish_windowed_read(6, true));
        assert!(reads.owns_delegated_read(7));
        assert!(!reads.finish_windowed_read(7, true));
        assert!(!reads.owns_delegated_read(7));
    }
}
