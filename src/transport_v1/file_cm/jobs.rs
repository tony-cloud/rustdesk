use super::super::file_ipc::{
    CmGrantGuard, CmRequest, Control, Disposition, Grant, Operation, ResultKind,
};
use crate::{ipc::FS, ui_cm_interface::get_max_validated_files};
use base::{
    fs::{self, DataSource, DigestCheckResult, JobType, ScanLimits, TransferJob},
    message_proto::{
        file_transfer_send_confirm_request::Union as Confirm, FileEntry, FileResponse,
        FileTransferBlock, FileTransferDigest, FileTransferSendConfirmRequest, Message,
        ReadEmptyDirsResponse,
    },
};
use hbb_common::{
    anyhow::{ensure, Context},
    config::Config,
    log,
    protobuf::Message as _,
    ResultType,
};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct FileJobs {
    reads: Vec<OwnedJob>,
    writes: Vec<OwnedJob>,
}

pub(super) struct FinishedWork {
    pub(super) jobs: FileJobs,
    pub(super) completion: Completion,
}

pub(super) enum Completion {
    Request(CmRequest, ResultType<Output>),
    Cancel(Grant, Option<FileAudit>),
}

struct OwnedJob {
    origin: Grant,
    job: TransferJob,
}

fn active_job(id: i32, jobs: &mut [OwnedJob]) -> Option<&mut TransferJob> {
    jobs.iter_mut()
        .find(|entry| entry.origin.job == id)
        .map(|entry| &mut entry.job)
}

fn remove_job(id: i32, jobs: &mut Vec<OwnedJob>) -> Option<TransferJob> {
    let index = jobs.iter().position(|entry| entry.origin.job == id)?;
    Some(jobs.remove(index).job)
}

pub(super) struct FileAudit {
    pub(super) action: &'static str,
    pub(super) data: String,
}

impl FileAudit {
    fn transfer(job: &TransferJob, done: bool, cancelled: bool, error: &str) -> Self {
        Self {
            action: "transfer",
            data: fs::serialize_transfer_job(job, done, cancelled, error),
        }
    }

    fn path(action: &'static str, connection: i32, id: i32, path: &str, dir: bool) -> Self {
        Self {
            action,
            data: serde_json::json!({
                "connId": connection, "id": id, "path": path, "dir": dir,
            })
            .to_string(),
        }
    }
}

#[derive(Default)]
pub(super) struct Settlement {
    pub(super) origin: Option<Grant>,
    terminal_read: Option<String>,
    discard_read: bool,
    discard_new_write: bool,
    audit: Option<FileAudit>,
}

pub(super) struct Output {
    pub(super) kind: ResultKind,
    pub(super) body: Vec<u8>,
    pub(super) settlement: Settlement,
}

impl Output {
    fn none() -> Self {
        Self {
            kind: ResultKind::None,
            body: Vec::new(),
            settlement: Settlement::default(),
        }
    }

    fn message(grant: Grant, kind: ResultKind, message: Message) -> ResultType<Self> {
        ensure!(
            message.compute_size() <= grant.plaintext_limit() as u64,
            "File response exceeds size limit"
        );
        Ok(Self {
            kind,
            body: message.write_to_bytes()?,
            settlement: Settlement::default(),
        })
    }

    fn error(grant: Grant, error: impl std::fmt::Display) -> ResultType<Self> {
        let mut error = error.to_string();
        let mut truncate = error.len().min(grant.plaintext_limit() - 64);
        while !error.is_char_boundary(truncate) {
            truncate -= 1;
        }
        error.truncate(truncate);
        Self::message(
            grant,
            ResultKind::Error,
            fs::new_error(grant.job, error, grant.file),
        )
    }

    fn with_audit(mut self, audit: FileAudit) -> Self {
        self.settlement.audit = Some(audit);
        self
    }
}

fn response(set: impl FnOnce(&mut FileResponse)) -> Message {
    let mut response = FileResponse::new();
    set(&mut response);
    let mut message = Message::new();
    message.set_file_response(response);
    message
}

impl FileJobs {
    pub(super) async fn process(mut self, request: CmRequest, guard: CmGrantGuard) -> FinishedWork {
        let result = self.produce(&request, &guard).await;
        FinishedWork {
            jobs: self,
            completion: Completion::Request(request, result),
        }
    }

    pub(super) fn cancel(mut self, origin: Grant, control: &Control) -> FinishedWork {
        let audit = self.cancel_origin(origin, control);
        FinishedWork {
            jobs: self,
            completion: Completion::Cancel(origin, audit),
        }
    }

    fn cancel_origin(&mut self, origin: Grant, control: &Control) -> Option<FileAudit> {
        if !control.grant_admitted(origin) {
            return None;
        }
        if let Some(index) = self.reads.iter().position(|entry| entry.origin == origin) {
            let job = self.reads.remove(index).job;
            return Some(FileAudit::transfer(&job, false, true, ""));
        }
        let index = self
            .writes
            .iter()
            .position(|entry| entry.origin == origin)?;
        let job = self.writes.remove(index).job;
        control.with_grant(origin, || job.remove_download_file());
        if control.selected_recovery() && !control.grant_admitted(origin) {
            return None;
        }
        Some(FileAudit::transfer(&job, false, true, ""))
    }

    pub(super) fn settle(
        &mut self,
        grant: Grant,
        disposition: Disposition,
        settled: bool,
        settlement: Settlement,
    ) -> Option<FileAudit> {
        if !settled {
            if settlement.discard_new_write {
                remove_job(grant.job, &mut self.writes);
            }
            if settlement.discard_read && settlement.terminal_read.is_none() {
                remove_job(grant.job, &mut self.reads);
            }
            return None;
        }
        if disposition == Disposition::Flushed {
            if let Some(error) = settlement.terminal_read {
                return remove_job(grant.job, &mut self.reads)
                    .map(|job| FileAudit::transfer(&job, error.is_empty(), false, &error));
            }
        }
        settlement.audit
    }

    async fn produce(&mut self, request: &CmRequest, guard: &CmGrantGuard) -> ResultType<Output> {
        if !guard.current() {
            return Ok(Output::none());
        }
        let command = request.decode_fs()?;
        if !guard.current() {
            return Ok(Output::none());
        }

        let grant = request.grant;
        let result = match command {
            Some(command) => self.dispatch(grant, command, guard).await,
            None => self.read_step(grant, guard).await,
        };
        if guard.selected_recovery() && !guard.current() {
            return Ok(Output::none());
        }
        let mut output = result.or_else(|error| Output::error(grant, error))?;
        let jobs = match grant.operation {
            Operation::OpenRead
            | Operation::OpenWindow
            | Operation::ReadStep
            | Operation::ConfirmRead
            | Operation::NextWindow => self.reads.as_slice(),
            Operation::NewWrite
            | Operation::WriteBlock
            | Operation::WriteDone
            | Operation::WriteError
            | Operation::WriteOffset
            | Operation::CheckDigest
            | Operation::Confirm => self.writes.as_slice(),
            _ => &[],
        };
        output.settlement.origin = jobs
            .iter()
            .find(|entry| entry.origin.job == grant.job)
            .map(|entry| entry.origin);
        Ok(output)
    }

    async fn dispatch(
        &mut self,
        grant: Grant,
        command: FS,
        guard: &CmGrantGuard,
    ) -> ResultType<Output> {
        let conn = grant.connection();
        let id = grant.job;
        let file = grant.file;
        let cancelled = || !guard.selected_recovery() && !guard.current();
        let plaintext = grant.plaintext_limit();
        let metadata_memory = grant.producer_memory_limit() - plaintext;
        let listing = || ScanLimits::new(plaintext, metadata_memory, None).with_cancel(&cancelled);
        let manifest = || {
            ScanLimits::new(plaintext, metadata_memory, Some(get_max_validated_files()))
                .with_cancel(&cancelled)
        };
        let output = match command {
            FS::ReadDir {
                dir,
                include_hidden,
            } => {
                let path = if dir.is_empty() {
                    Config::get_home()
                } else {
                    fs::get_path(&dir)
                };
                let directory =
                    guard.submit(|| fs::read_dir_bounded(&path, include_hidden, listing()))??;
                Output::message(
                    grant,
                    ResultKind::Directory,
                    response(|out| out.set_dir(directory)),
                )?
            }
            FS::ReadEmptyDirs {
                dir,
                include_hidden,
            } => {
                let empty_dirs = guard.submit(|| {
                    fs::get_empty_dirs_recursive_bounded(&dir, include_hidden, listing())
                })??;
                Output::message(
                    grant,
                    ResultKind::EmptyDirs,
                    response(|out| {
                        out.set_empty_dirs(ReadEmptyDirsResponse {
                            path: dir,
                            empty_dirs,
                            ..Default::default()
                        })
                    }),
                )?
            }
            FS::ReadAllFiles {
                path,
                include_hidden,
                ..
            } => {
                let files = guard.submit(|| {
                    fs::get_recursive_files_bounded(&path, include_hidden, manifest())
                })??;
                Output::message(grant, ResultKind::Directory, fs::new_dir(id, path, files))?
            }
            FS::ReadFile {
                path,
                include_hidden,
                overwrite_detection,
                ..
            } => {
                ensure!(
                    self.reads.iter().all(|entry| entry.origin.job != id),
                    "Read job already active"
                );
                let job = guard.submit(|| {
                    TransferJob::new_read_bounded(
                        id,
                        JobType::Generic,
                        String::new(),
                        DataSource::FilePath(PathBuf::from(&path)),
                        file,
                        include_hidden,
                        true,
                        overwrite_detection,
                        manifest(),
                    )
                })??;
                self.open_read(grant, path, job)?
            }
            #[cfg(windows)]
            FS::OpenWindowedRead {
                path,
                include_hidden,
                ..
            } => {
                ensure!(
                    self.reads
                        .iter()
                        .all(|entry| entry.origin.job != id && entry.job.read_window.is_none())
                        && self.writes.iter().all(|entry| entry.origin.job != id),
                    "Read job already active"
                );
                let job = guard
                    .submit_async(TransferJob::new_windowed_read(
                        id,
                        path.clone(),
                        include_hidden,
                    ))
                    .await??;
                self.open_read(grant, path, job)?
            }
            #[cfg(windows)]
            FS::NextReadWindow { written_blocks, .. } => {
                let Some(window) =
                    active_job(id, &mut self.reads).and_then(|job| job.read_window.as_mut())
                else {
                    return Ok(Output::none());
                };
                let mut output = match window.grant(written_blocks) {
                    Ok(_) => Output::none(),
                    Err(error) => {
                        let mut output = Output::error(grant, &error)?;
                        output.settlement.terminal_read = Some(error.to_string());
                        output
                    }
                };
                output.settlement.discard_read = true;
                output
            }
            #[cfg(windows)]
            FS::StopWindowedRead { .. } => {
                let mut output = Output::none();
                if let Some(index) = self
                    .reads
                    .iter()
                    .position(|entry| entry.origin.job == id && entry.job.read_window.is_some())
                {
                    let job = self.reads.remove(index).job;
                    output.settlement.audit = Some(FileAudit::transfer(&job, false, true, ""));
                }
                output
            }
            FS::CancelRead { .. } => {
                let mut output = Output::none();
                if let Some(job) = remove_job(id, &mut self.reads) {
                    output.settlement.audit = Some(FileAudit::transfer(&job, false, true, ""));
                }
                output
            }
            FS::SendConfirmForRead {
                skip, offset_blk, ..
            } => {
                let mut output = Output::none();
                if let Some(job) = active_job(id, &mut self.reads) {
                    if job.read_window.is_none() && job.file_num() == file && guard.current() {
                        let confirmation = if skip {
                            Confirm::Skip(true)
                        } else {
                            Confirm::OffsetBlk(offset_blk)
                        };
                        guard
                            .submit_async(job.confirm(&confirm(id, file, confirmation)))
                            .await?;
                        output.settlement.discard_read = true;
                    }
                }
                output
            }
            FS::NewWrite {
                path,
                files,
                overwrite_detection,
                total_size,
                conn_id,
                ..
            } => {
                ensure!(
                    self.writes.iter().all(|entry| entry.origin.job != id),
                    "Write job already active"
                );
                let mut job = TransferJob::new_write(
                    id,
                    JobType::Generic,
                    String::new(),
                    DataSource::FilePath(PathBuf::from(path)),
                    file,
                    false,
                    false,
                    overwrite_detection,
                );
                let entries = files
                    .into_iter()
                    .map(|(name, modified_time)| FileEntry {
                        name,
                        modified_time,
                        ..Default::default()
                    })
                    .collect();
                if !guard.current() {
                    return Ok(Output::none());
                }
                guard.submit(|| job.set_files(entries))??;
                job.total_size = total_size;
                job.conn_id = conn_id;
                let mut output =
                    Output::none().with_audit(FileAudit::transfer(&job, false, false, ""));
                output.settlement.discard_new_write = true;
                self.writes.push(OwnedJob { origin: grant, job });
                output
            }
            FS::CancelWrite { .. } => {
                let mut output = Output::none();
                if let Some(job) = remove_job(id, &mut self.writes) {
                    if guard.current() {
                        guard.submit(|| job.remove_download_file())?;
                    }
                    output.settlement.audit = Some(FileAudit::transfer(&job, false, true, ""));
                }
                output
            }
            FS::WriteBlock {
                data, compressed, ..
            } => {
                let Some(job) = active_job(id, &mut self.writes) else {
                    return Ok(Output::none());
                };
                if !guard.current() {
                    return Ok(Output::none());
                }
                let result = guard
                    .submit_async(job.write_bounded(FileTransferBlock {
                        id,
                        file_num: file,
                        data,
                        compressed,
                        ..Default::default()
                    }))
                    .await?;
                let output = match result {
                    Ok(()) => Output::none(),
                    Err(error) => Output::error(grant, error)?,
                };
                output.with_audit(FileAudit::transfer(job, false, false, ""))
            }
            FS::WriteDone { .. } => {
                let Some(job) = remove_job(id, &mut self.writes) else {
                    return Ok(Output::none());
                };
                if !guard.current() {
                    return Ok(Output::none());
                }
                guard.submit(|| job.modify_time())?;
                Output::message(grant, ResultKind::Done, fs::new_done(id, file))?
                    .with_audit(FileAudit::transfer(&job, true, false, ""))
            }
            FS::WriteError { err, .. } => {
                let Some(job) = remove_job(id, &mut self.writes) else {
                    return Ok(Output::none());
                };
                Output::error(grant, &err)?
                    .with_audit(FileAudit::transfer(&job, false, false, &err))
            }
            FS::CheckDigest {
                file_size,
                last_modified,
                is_upload,
                is_resume,
                ..
            } => {
                let Some(job) = active_job(id, &mut self.writes) else {
                    return Ok(Output::none());
                };
                check_digest(
                    grant,
                    guard,
                    job,
                    file_size,
                    last_modified,
                    is_upload,
                    is_resume,
                )?
            }
            FS::SendConfirm(bytes) => {
                let confirmation = FileTransferSendConfirmRequest::parse_from_bytes(&bytes)?;
                self.confirm_write(guard, id, &confirmation).await?;
                Output::none()
            }
            FS::WriteOffset { offset_blk, .. } => {
                self.confirm_write(
                    guard,
                    id,
                    &confirm(id, file, Confirm::OffsetBlk(offset_blk)),
                )
                .await?;
                Output::none()
            }
            FS::RemoveFile { path, .. } => {
                ensure!(guard.current(), "File removal revoked");
                guard.submit(|| fs::remove_file(&path))??;
                Output::message(grant, ResultKind::Done, fs::new_done(id, file))?
                    .with_audit(FileAudit::path("remove", conn, id, &path, false))
            }
            FS::RemoveDir {
                path, recursive, ..
            } => {
                ensure!(guard.current(), "Directory removal revoked");
                if recursive {
                    remove_empty_tree(&fs::get_path(&path), guard, metadata_memory)?;
                } else {
                    guard.submit(|| std::fs::remove_dir(fs::get_path(&path)))??;
                }
                Output::message(grant, ResultKind::Done, fs::new_done(id, file))?
                    .with_audit(FileAudit::path("remove", conn, id, &path, true))
            }
            FS::CreateDir { path, .. } => {
                ensure!(guard.current(), "Directory creation revoked");
                guard.submit(|| fs::create_dir(&path))??;
                Output::message(grant, ResultKind::Done, fs::new_done(id, file))?
                    .with_audit(FileAudit::path("create_dir", conn, id, &path, true))
            }
            FS::Rename { path, new_name, .. } => {
                ensure!(guard.current(), "File rename revoked");
                guard.submit(|| fs::rename_file(&path, &new_name))??;
                Output::message(grant, ResultKind::Done, fs::new_done(id, file))?.with_audit(
                    FileAudit {
                        action: "rename",
                        data:
                            serde_json::json!({"connId": conn, "path": path, "newName": new_name})
                                .to_string(),
                    },
                )
            }
        };
        Ok(output)
    }

    fn open_read(
        &mut self,
        grant: Grant,
        path: String,
        mut job: TransferJob,
    ) -> ResultType<Output> {
        job.conn_id = grant.connection();
        let entries = job.files();
        let owned = entries.capacity() * std::mem::size_of::<FileEntry>()
            + entries
                .iter()
                .map(|entry| entry.name.capacity())
                .sum::<usize>();
        // The traversal has released its working memory. Both the job and the
        // response hold a manifest during serialization.
        let manifest_memory = grant.producer_memory_limit() - grant.plaintext_limit();
        ensure!(
            owned <= manifest_memory / 2,
            "Read job manifest exceeds retained memory limit"
        );
        let mut output = Output::message(
            grant,
            ResultKind::Directory,
            fs::new_dir(grant.job, path, entries.clone()),
        )?
        .with_audit(FileAudit::transfer(&job, false, false, ""));
        output.settlement.discard_read = true;
        self.reads.push(OwnedJob { origin: grant, job });
        Ok(output)
    }

    async fn confirm_write(
        &mut self,
        guard: &CmGrantGuard,
        id: i32,
        confirmation: &FileTransferSendConfirmRequest,
    ) -> ResultType<()> {
        if let Some(job) = active_job(id, &mut self.writes) {
            if guard.current() {
                guard.submit_async(job.confirm(confirmation)).await?;
            }
        }
        Ok(())
    }

    async fn read_step(&mut self, grant: Grant, guard: &CmGrantGuard) -> ResultType<Output> {
        let Some(job) = active_job(grant.job, &mut self.reads) else {
            return Ok(Output::none());
        };
        if job.file_num() != grant.file
            || job.is_last_job
            || !job.read_eligible()
            || (job.file_is_waiting() && !job.file_confirmed())
            || !guard.current()
        {
            return Ok(Output::none());
        }

        let mut output = if job.read_window.is_some() {
            read_block(grant, guard, job).await?
        } else {
            match guard.submit_async(job.init_data_stream_for_cm()).await? {
                Ok(Some((last_modified, file_size))) => Output::message(
                    grant,
                    ResultKind::Digest,
                    response(|out| {
                        out.set_digest(FileTransferDigest {
                            id: grant.job,
                            file_num: grant.file,
                            last_modified,
                            file_size,
                            is_resume: job.is_resume,
                            ..Default::default()
                        })
                    }),
                )?,
                Ok(None) => read_block(grant, guard, job).await?,
                Err(error) => terminal_error(grant, error)?,
            }
        };
        output.settlement.discard_read = true;
        if output.settlement.terminal_read.is_none() {
            output.settlement.audit = Some(FileAudit::transfer(job, false, false, ""));
        }
        Ok(output)
    }
}

async fn read_block(
    grant: Grant,
    guard: &CmGrantGuard,
    job: &mut TransferJob,
) -> ResultType<Output> {
    if !guard.current() {
        return Ok(Output::none());
    }
    match guard.submit_async(job.read()).await? {
        Ok(Some(block)) => Output::message(grant, ResultKind::Block, fs::new_block(block)),
        Ok(None) if job.job_completed() => {
            if let Some(error) = job.job_error() {
                return terminal_error(grant, error);
            }
            let mut output =
                Output::message(grant, ResultKind::Done, fs::new_done(grant.job, grant.file))?;
            output.settlement.terminal_read = Some(String::new());
            Ok(output)
        }
        Ok(None) => Ok(Output::none()),
        Err(error) => terminal_error(grant, error),
    }
}

fn terminal_error(grant: Grant, error: impl std::fmt::Display) -> ResultType<Output> {
    let error = error.to_string();
    let mut output = Output::error(grant, &error)?;
    output.settlement.terminal_read = Some(error);
    Ok(output)
}

fn confirm(id: i32, file_num: i32, action: Confirm) -> FileTransferSendConfirmRequest {
    FileTransferSendConfirmRequest {
        id,
        file_num,
        union: Some(action),
        ..Default::default()
    }
}

fn check_digest(
    grant: Grant,
    guard: &CmGrantGuard,
    job: &mut TransferJob,
    file_size: u64,
    last_modified: u64,
    is_upload: bool,
    is_resume: bool,
) -> ResultType<Output> {
    let Some(entry) = job.files().get(grant.file as usize) else {
        return Ok(Output::none());
    };
    let DataSource::FilePath(directory) = &job.data_source else {
        return Ok(Output::none());
    };
    let path = fs::get_string(&TransferJob::join(directory, &entry.name));
    let digest = FileTransferDigest {
        id: grant.job,
        file_num: grant.file,
        last_modified,
        file_size,
        ..Default::default()
    };
    ensure!(guard.current(), "File digest check revoked");
    let result = guard.submit(|| fs::is_write_need_confirmation(is_resume, &path, &digest))??;
    job.set_digest(file_size, last_modified);
    match result {
        DigestCheckResult::NeedConfirm(mut digest) => {
            digest.is_upload = is_upload;
            Output::message(
                grant,
                ResultKind::Digest,
                response(|out| out.set_digest(digest)),
            )
        }
        DigestCheckResult::IsSame => Output::message(
            grant,
            ResultKind::Confirm,
            fs::new_send_confirm(confirm(grant.job, grant.file, Confirm::Skip(true))),
        ),
        DigestCheckResult::NoSuchFile => Output::message(
            grant,
            ResultKind::Confirm,
            fs::new_send_confirm(confirm(grant.job, grant.file, Confirm::OffsetBlk(0))),
        ),
    }
}

fn remove_empty_tree(path: &Path, guard: &CmGrantGuard, memory: usize) -> ResultType<()> {
    use base::message_proto::FileType;

    fn remove(
        path: &Path,
        guard: &CmGrantGuard,
        memory: usize,
        visited: &mut usize,
        depth: usize,
    ) -> ResultType<()> {
        ensure!(depth < 64, "Directory tree exceeds depth limit");
        ensure!(guard.current(), "Directory removal revoked");
        let cancelled = || !guard.selected_recovery() && !guard.current();
        let listing = guard.submit(|| {
            fs::read_dir_bounded(
                path,
                true,
                ScanLimits::new(memory, memory, Some(*visited)).with_cancel(&cancelled),
            )
        })??;
        *visited -= listing.entries.len();
        let retained = listing.entries.capacity() * std::mem::size_of::<FileEntry>()
            + listing
                .entries
                .iter()
                .map(|entry| entry.name.capacity())
                .sum::<usize>()
            + listing.path.capacity();
        let spare = memory
            .checked_sub(retained)
            .context("Directory tree exceeds size limit")?;
        for entry in listing.entries {
            ensure!(guard.current(), "Directory removal revoked");
            let child = path.join(&entry.name);
            let child_memory = spare
                .checked_sub(child.capacity())
                .context("Directory tree exceeds size limit")?;
            match entry.entry_type.enum_value() {
                Ok(FileType::Dir) => {
                    if let Err(error) = remove(&child, guard, child_memory, visited, depth + 1) {
                        if error.downcast_ref::<std::io::Error>().is_none() {
                            return Err(error);
                        }
                        log::trace!("Cannot list empty directory for removal: {error}");
                    }
                }
                Ok(FileType::DirLink | FileType::FileLink) => {
                    if let Err(error) = guard.submit(|| std::fs::remove_file(child))? {
                        log::trace!("Cannot remove link during empty directory removal: {error}");
                    }
                }
                _ => {}
            }
        }
        ensure!(guard.current(), "Directory removal revoked");
        if let Err(error) = guard.submit(|| std::fs::remove_dir(path))? {
            log::trace!("Cannot remove empty directory: {error}");
        }
        Ok(())
    }

    remove(path, guard, memory, &mut (256 * 1024), 0)
}
