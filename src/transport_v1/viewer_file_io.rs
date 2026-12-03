use super::{
    file_ingress::{Command, FileIngress, SendFailure},
    file_pump::{FilePump, FileReceipt},
    file_scope::{peer_record, PeerRecord, Phase},
    session::{RecordBudget, RecordClass, RecordPermit, SessionWriter},
    viewer_file_work::{Production, Ready, Scan},
    FILE_WRITE_WORKSPACE_BYTES, MAX_FRAME_BYTES,
};
use base::{
    fs::TransferJob,
    message_proto::{file_action, file_response, message, FileTransferBlock, Message},
};
use hbb_common::{
    anyhow::{anyhow, ensure},
    protobuf::Message as _,
    tokio::{self, sync::mpsc},
    ResultType, Stream,
};
use std::{future, sync::Arc};

pub(crate) const METADATA_BYTES: usize = 1024 * 1024;
pub(crate) const SCAN_RETAINED_BYTES: usize = 4 * METADATA_BYTES;
const REPLY_BYTES: usize = 64;
// The receiving CM represents the manifest as both FileEntry and (name, size).
pub(crate) const MAX_UPLOAD_ENTRIES: usize = METADATA_BYTES
    / (std::mem::size_of::<base::message_proto::FileEntry>()
        + std::mem::size_of::<(String, u64)>());

enum Fence {
    Session,
    Job(i32),
    Read(FileReceipt),
}

pub(crate) enum Finished {
    Idle,
    Command(Command),
    WriteError(i32, String),
}

pub(crate) struct ViewerFiles {
    ingress: Arc<FileIngress>,
    budget: RecordBudget,
    writer: Option<SessionWriter<Message, Fence>>,
    pump: FilePump,
    reply: Option<RecordPermit>,
    pub(crate) producing: Option<Production>,
    scan: Option<Scan>,
    error: Option<hbb_common::anyhow::Error>,
}

impl ViewerFiles {
    pub(crate) fn scanned_job(&mut self) -> ResultType<TransferJob> {
        match self.scan.take() {
            Some(Scan::Job(job)) => job,
            _ => Err(anyhow!("Missing admitted file manifest")),
        }
    }

    pub(crate) fn scanned_files(&mut self) -> ResultType<Vec<base::message_proto::FileEntry>> {
        match self.scan.take() {
            Some(Scan::Remove(files)) => files,
            _ => Err(anyhow!("Missing admitted file listing")),
        }
    }

    pub(crate) fn enter(
        stream: &mut Stream,
        ingress: Arc<FileIngress>,
        legacy: &mut mpsc::UnboundedReceiver<crate::client::Data>,
    ) -> ResultType<(Self, Vec<SendFailure>)> {
        stream.set_max_packet_length(MAX_FRAME_BYTES);
        let (budget, rejected) = ingress.enter(stream, legacy)?;
        Ok((
            Self {
                ingress,
                budget,
                writer: None,
                pump: FilePump::default(),
                reply: None,
                producing: None,
                scan: None,
                error: None,
            },
            rejected,
        ))
    }

    pub(crate) fn promote(&mut self, stream: &mut Stream) -> ResultType<()> {
        ensure!(self.writer.is_none(), "File session is already authorized");
        stream.set_max_packet_length(
            METADATA_BYTES + hbb_common::sodiumoxide::crypto::secretbox::MACBYTES,
        );
        let (writer, worker) = SessionWriter::start_with_budget(stream, self.budget.clone())?;
        self.ingress.authorize()?;
        self.writer = Some(writer);
        tokio::spawn(worker.run());
        Ok(())
    }

    pub(crate) fn authorized(&self) -> bool {
        self.writer.is_some()
    }

    pub(crate) fn fail(&mut self, error: hbb_common::anyhow::Error) {
        self.ingress.close();
        if self.error.is_none() {
            self.error = Some(error);
        }
    }

    pub(crate) fn outcome(&mut self) -> ResultType<()> {
        self.error.take().map_or(Ok(()), Err)
    }

    pub(crate) fn writer_busy(&self) -> bool {
        self.writer
            .as_ref()
            .is_some_and(|w| w.in_flight_fence().is_some())
    }

    fn phase(&self) -> Phase {
        if self.authorized() {
            Phase::Authorized
        } else {
            Phase::Login
        }
    }

    pub(crate) fn needs_dispatch(&self, bytes: &[u8]) -> ResultType<bool> {
        self.budget.check_open()?;
        super::file_wire::needs_dispatch(self.phase(), bytes)
    }

    pub(crate) fn begin_peer(&mut self, msg: &Message) -> ResultType<PeerRecord> {
        self.budget.check_open()?;
        let choice = peer_record(self.phase(), msg);
        if self.authorized() && choice == PeerRecord::Dispatch {
            // A digest decision, write error or rejected directory may each generate
            // one reply. Reserve before any filesystem or job effect.
            let need = match msg.union.as_ref() {
                Some(message::Union::TestDelay(t)) if !t.from_client => {
                    Some((RecordClass::Control, usize::try_from(msg.compute_size())?))
                }
                Some(message::Union::FileResponse(r)) => {
                    use file_response::Union::*;
                    let (id, reply) = match r.union.as_ref() {
                        Some(Digest(d)) => (d.id, Some(RecordClass::Ordinary)),
                        Some(Dir(d)) => (d.id, Some(RecordClass::Control)),
                        Some(Block(b)) => (b.id, Some(RecordClass::Control)),
                        Some(Error(e)) => (e.id, None),
                        Some(Done(d)) => (d.id, None),
                        _ => return Ok(choice),
                    };
                    if !self.ingress.job_current(id) {
                        return Ok(PeerRecord::Ignore);
                    }
                    reply.map(|class| (class, REPLY_BYTES))
                }
                Some(message::Union::FileAction(a)) => {
                    if matches!(a.union.as_ref(), Some(file_action::Union::SendConfirm(c)) if !self.ingress.job_current(c.id))
                    {
                        return Ok(PeerRecord::Ignore);
                    }
                    None
                }
                _ => None,
            };
            if let Some((class, maximum)) = need {
                self.reply = Some(self.budget.try_reserve(
                    class,
                    std::mem::size_of::<Message>(),
                    maximum,
                )?);
            }
        }
        Ok(choice)
    }

    pub(crate) fn take_reply(&mut self) -> Option<RecordPermit> {
        self.reply.take()
    }

    pub(crate) fn restore_reply(&mut self, permit: Option<RecordPermit>) {
        self.reply = permit;
    }

    pub(crate) fn begin_command(&mut self, command: Command) -> ResultType<crate::client::Data> {
        self.budget.check_open()?;
        self.reply = Some(command.permit);
        Ok(command.data)
    }

    pub(crate) fn end_dispatch(&mut self) {
        self.reply = None;
    }

    pub(crate) fn offer(&mut self, message: Message) -> ResultType<()> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| anyhow!("File session is not authorized"))?;
        let permit = self
            .reply
            .take()
            .ok_or_else(|| anyhow!("File handler produced unreserved output"))?;
        let fence = match message.union.as_ref() {
            Some(message::Union::FileAction(action)) => match action.union.as_ref() {
                Some(file_action::Union::Send(r)) => Fence::Job(r.id),
                Some(file_action::Union::Receive(r)) => Fence::Job(r.id),
                Some(file_action::Union::SendConfirm(r)) => Fence::Job(r.id),
                Some(file_action::Union::RemoveFile(r)) => Fence::Job(r.id),
                Some(file_action::Union::RemoveDir(r)) => Fence::Job(r.id),
                Some(file_action::Union::AllFiles(r)) => Fence::Job(r.id),
                _ => Fence::Session,
            },
            _ => Fence::Session,
        };
        writer.offer(permit, message, fence)
    }

    pub(crate) fn cancel(&mut self, id: i32, remove_partial: bool) {
        if let Some(work) = self.producing.as_mut().filter(|work| work.id == id) {
            work.cancel(remove_partial);
        }
        self.pump.cancel(id);
        if let Some(writer) = self.writer.as_mut() {
            writer.discard_uncommitted(|fence| match fence {
                Fence::Job(job) => *job != id,
                Fence::Read(receipt) => receipt.job_id() != id,
                Fence::Session => true,
            });
        }
    }

    pub(crate) fn start_read(
        &mut self,
        jobs: &mut Vec<TransferJob>,
    ) -> ResultType<Option<tokio::task::JoinHandle<Ready>>> {
        let Some((index, permit)) =
            self.pump
                .reserve(jobs, &self.budget, |id| self.ingress.job_current(id), true)?
        else {
            return Ok(None);
        };
        let (work, task) = Production::read(
            jobs.remove(index),
            index,
            permit,
            self.budget.clone(),
            self.ingress.clone(),
        );
        self.producing = Some(work);
        Ok(Some(task))
    }

    pub(crate) fn start_write(
        &mut self,
        jobs: &mut Vec<TransferJob>,
        block: FileTransferBlock,
    ) -> ResultType<Option<tokio::task::JoinHandle<Ready>>> {
        let Some(index) = jobs.iter().position(|job| job.id() == block.id) else {
            return Ok(None);
        };
        ensure!(
            block.data.len() <= base::fs::FILE_BLOCK_SIZE,
            "File block exceeds wire size limit"
        );
        let job = &jobs[index];
        let path = match &job.data_source {
            base::fs::DataSource::FilePath(path) => path.as_os_str().len(),
            _ => return Err(anyhow!("Unexpected file download destination")),
        };
        let retained = FILE_WRITE_WORKSPACE_BYTES
            .saturating_add(path)
            .saturating_add(job.remote.len())
            .saturating_add(std::mem::size_of::<base::fs::TransferJobMeta>());
        let input = self
            .budget
            .try_reserve(RecordClass::Ordinary, retained, 0)?;
        let reply = self
            .reply
            .take()
            .ok_or_else(|| anyhow!("Missing file write error credit"))?;
        let (work, task) = Production::write(
            jobs.remove(index),
            index,
            block,
            input,
            reply,
            self.ingress.clone(),
        );
        self.producing = Some(work);
        Ok(Some(task))
    }

    pub(crate) fn start_scan(
        &mut self,
        command: Command,
        overwrite: bool,
        id: i32,
    ) -> tokio::task::JoinHandle<Ready> {
        let (work, task) = Production::scan(command, self.ingress.clone(), overwrite, id);
        self.producing = Some(work);
        task
    }

    pub(crate) fn finish(
        &mut self,
        result: Ready,
        jobs: &mut Vec<TransferJob>,
        writes: &mut Vec<TransferJob>,
    ) -> ResultType<Finished> {
        self.budget.check_open()?;
        let work = self
            .producing
            .take()
            .ok_or_else(|| anyhow!("Missing active file operation"))?;
        if !work.current() || !self.ingress.job_current(work.id) {
            if let Ready::Write { job, .. } = result {
                if (work.remove_partial || work.current()) && self.budget.check_open().is_ok() {
                    job.remove_download_file();
                }
            }
            return Ok(Finished::Idle);
        }
        match result {
            Ready::Scan(command, scan) => {
                self.scan = Some(scan);
                Ok(Finished::Command(command))
            }
            Ready::Write {
                job, result, reply, ..
            } => {
                let (index, _) = work
                    .saved
                    .ok_or_else(|| anyhow!("Missing write job metadata"))?;
                let id = job.id();
                writes.insert(index.min(writes.len()), job);
                match result {
                    Ok(()) => Ok(Finished::Idle),
                    Err(error) => {
                        self.reply = Some(reply);
                        Ok(Finished::WriteError(id, error.to_string()))
                    }
                }
            }
            Ready::Read(job, record) => {
                let (index, _) = work
                    .saved
                    .ok_or_else(|| anyhow!("Missing read job metadata"))?;
                jobs.insert(index.min(jobs.len()), job);
                let record = record?;
                self.pump.track(&record);
                self.writer
                    .as_mut()
                    .ok_or_else(|| anyhow!("Missing file writer"))?
                    .offer(record.permit, record.message, Fence::Read(record.receipt))?;
                Ok(Finished::Idle)
            }
        }
    }

    pub(crate) fn retire(&mut self) {
        self.ingress.close();
        self.writer.take();
    }

    pub(crate) fn commit(&mut self, stream: &mut Stream) -> ResultType<()> {
        self.budget.check_open()?;
        if let Some(writer) = self.writer.as_mut() {
            writer.commit_next(
                stream,
                |fence| match fence {
                    Fence::Session => true,
                    Fence::Job(id) => self.ingress.job_current(*id),
                    Fence::Read(receipt) => {
                        self.pump.current(receipt) && self.ingress.job_current(receipt.job_id())
                    }
                },
                |m| Ok(m.write_to_bytes()?),
            )?;
        }
        Ok(())
    }

    pub(crate) async fn flushed(&mut self, jobs: &mut Vec<TransferJob>) -> ResultType<()> {
        let Some(writer) = self.writer.as_mut() else {
            return future::pending().await;
        };
        if let Fence::Read(receipt) = writer.write_done().await? {
            self.pump.flushed(&receipt, jobs);
        }
        Ok(())
    }
}

impl Drop for ViewerFiles {
    fn drop(&mut self) {
        self.ingress.close();
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use crate::transport_v1::{file_ingress::SessionDataSender, session::tests::secured_pair};
    use std::{fs, path::PathBuf, time::Duration};

    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn admitted_upload_scans_a_small_directory_with_viewer_limits() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut pair = secured_pair().await;
            let (tx, mut old) = mpsc::unbounded_channel();
            let sender = SessionDataSender::candidate(tx);
            let gate = sender.file_gate().unwrap().clone();
            let (mut files, _) =
                ViewerFiles::enter(&mut pair.client, gate.clone(), &mut old).unwrap();
            files.promote(&mut pair.client).unwrap();

            let dir = Directory(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
            fs::create_dir(&dir.0).unwrap();
            fs::write(dir.0.join("entry"), b"one").unwrap();
            let path = dir.0.to_str().unwrap();
            sender
                .send(crate::client::Data::SendFiles((
                    7,
                    0,
                    path.to_owned(),
                    "dest".to_owned(),
                    0,
                    false,
                    false,
                )))
                .unwrap();
            let work = gate.recv(false, false).await.unwrap().unwrap();
            let result = files.start_scan(work, false, 7).await.unwrap();
            let Finished::Command(command) = files
                .finish(result, &mut Vec::new(), &mut Vec::new())
                .unwrap()
            else {
                panic!("Expected scan result")
            };
            files.begin_command(command).unwrap();
            let job = files.scanned_job().unwrap();
            assert_eq!(job.files().len(), 1);
            assert_eq!(job.files()[0].name, "entry");
            assert_eq!(job.total_size(), 3);
            files.end_dispatch();
            sender
                .send(crate::client::Data::RemoveDirAll((
                    7,
                    path.to_owned(),
                    false,
                    false,
                )))
                .unwrap();
            let work = gate.recv(false, false).await.unwrap().unwrap();
            let result = files.start_scan(work, false, 7).await.unwrap();
            let Finished::Command(command) = files
                .finish(result, &mut Vec::new(), &mut Vec::new())
                .unwrap()
            else {
                panic!("Expected scan result")
            };
            files.begin_command(command).unwrap();
            assert_eq!(files.scanned_files().unwrap(), *job.files());
        })
        .await
        .unwrap();
    }
}
