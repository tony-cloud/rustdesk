use super::{
    authority::AuthorityCheck,
    file_ingress::{Command, FileIngress},
    file_pump::{FilePump, FileRecord},
    recovery::{guarded_file, Terminal},
    session::{RecordBudget, RecordPermit},
    viewer_file_io::{MAX_UPLOAD_ENTRIES, METADATA_BYTES, SCAN_RETAINED_BYTES},
};
use crate::client::Data;
use base::{
    fs::{self, TransferJob, TransferJobMeta},
    message_proto::{FileEntry, FileTransferBlock},
};
use hbb_common::{
    anyhow::{anyhow, ensure},
    protobuf::{rt::compute_raw_varint64_size, Message as _},
    tokio::{self, task::JoinHandle},
    ResultType,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

pub(crate) enum Scan {
    Job(ResultType<TransferJob>),
    Remove(ResultType<Vec<FileEntry>>),
}

pub(crate) enum Ready {
    Scan(Command, Scan),
    Read(TransferJob, ResultType<FileRecord>),
    Write {
        job: TransferJob,
        result: ResultType<()>,
        reply: RecordPermit,
        _input: RecordPermit,
    },
}

pub(crate) struct Production {
    pub(crate) id: i32,
    cancelled: Arc<AtomicBool>,
    pub(crate) remove_partial: bool,
    pub(crate) saved: Option<(usize, TransferJobMeta)>,
}

pub(crate) fn check_upload(job: &TransferJob) -> ResultType<()> {
    ensure!(
        job.files().len() <= MAX_UPLOAD_ENTRIES && job.remote.len() <= 16 * 1024,
        "File manifest exceeds its metadata limit"
    );
    let mut wire = 64 + job.remote.len() as u64;
    let mut cm = 17 + job.remote.len();
    for file in job.files() {
        let n = file.compute_size();
        wire = wire
            .saturating_add(1 + compute_raw_varint64_size(n))
            .saturating_add(n);
        cm = cm.saturating_add(12).saturating_add(file.name.len());
        ensure!(
            wire <= METADATA_BYTES as u64 && cm <= METADATA_BYTES && file.name.len() <= 16 * 1024,
            "File manifest exceeds its metadata limit"
        );
    }
    Ok(())
}

impl Production {
    fn new(id: i32) -> Self {
        Self {
            id,
            cancelled: Arc::new(AtomicBool::new(false)),
            saved: None,
            remove_partial: false,
        }
    }

    pub(crate) fn cancel(&mut self, remove_partial: bool) {
        self.remove_partial |= remove_partial;
        self.cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn current(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn scan(
        command: Command,
        ingress: Arc<FileIngress>,
        overwrite: bool,
        id: i32,
        authority: Option<AuthorityCheck>,
    ) -> (Self, JoinHandle<Ready>) {
        let work = Self::new(id);
        let cancelled = work.cancelled.clone();
        let task = tokio::task::spawn_blocking(move || {
            let stop = || cancelled.load(Ordering::Acquire) || !ingress.job_current(id);
            let scan = || match &command.data {
                Data::AddJob((_, _, path, to, num, hidden, false))
                | Data::SendFiles((_, _, path, to, num, hidden, false)) => {
                    let result = (|| {
                        let encoded = (METADATA_BYTES - 64)
                            .checked_sub(to.len())
                            .ok_or_else(|| anyhow!("File manifest exceeds its metadata limit"))?;
                        TransferJob::new_read_bounded(
                            id,
                            fs::JobType::Generic,
                            to.clone(),
                            fs::DataSource::FilePath(path.into()),
                            *num,
                            *hidden,
                            false,
                            overwrite,
                            fs::ScanLimits::new(
                                encoded,
                                SCAN_RETAINED_BYTES,
                                Some(MAX_UPLOAD_ENTRIES),
                            )
                            .with_cancel(&stop),
                        )
                    })();
                    Scan::Job(result.and_then(|job| {
                        check_upload(&job)?;
                        Ok(job)
                    }))
                }
                Data::RemoveDirAll((_, path, false, hidden)) => {
                    Scan::Remove(fs::get_recursive_files_bounded(
                        path,
                        *hidden,
                        fs::ScanLimits::new(METADATA_BYTES, SCAN_RETAINED_BYTES, None)
                            .with_cancel(&stop),
                    ))
                }
                _ => Scan::Job(Err(anyhow!("Unexpected file scan command"))),
            };
            let result = match authority {
                Some(check) => check
                    .with_current(|_| scan())
                    .unwrap_or_else(|| Scan::Job(Err(Terminal::Revoked.into()))),
                None => scan(),
            };
            Ready::Scan(command, result)
        });
        (work, task)
    }

    pub(crate) fn write(
        mut job: TransferJob,
        index: usize,
        block: FileTransferBlock,
        input: RecordPermit,
        reply: RecordPermit,
        ingress: Arc<FileIngress>,
        authority: Option<AuthorityCheck>,
    ) -> (Self, JoinHandle<Ready>) {
        let id = job.id();
        let mut work = Self::new(id);
        work.saved = Some((index, job.gen_meta()));
        let cancelled = work.cancelled.clone();
        let task = tokio::spawn(async move {
            let result = async {
                ensure!(
                    !cancelled.load(Ordering::Acquire) && ingress.job_current(id),
                    "File write cancelled"
                );
                guarded_file(
                    authority.as_ref(),
                    || !cancelled.load(Ordering::Acquire) && ingress.job_current(id),
                    job.write_bounded(block),
                )
                .await
            }
            .await;
            Ready::Write {
                job,
                result,
                reply,
                _input: input,
            }
        });
        (work, task)
    }

    pub(crate) fn read(
        mut job: TransferJob,
        index: usize,
        permit: RecordPermit,
        budget: RecordBudget,
        ingress: Arc<FileIngress>,
        authority: Option<AuthorityCheck>,
    ) -> (Self, JoinHandle<Ready>) {
        let id = job.id();
        let mut work = Self::new(id);
        work.saved = Some((index, job.gen_meta()));
        let cancelled = work.cancelled.clone();
        let task = tokio::spawn(async move {
            let result = async {
                ensure!(
                    !cancelled.load(Ordering::Acquire) && ingress.job_current(id),
                    "File read cancelled"
                );
                guarded_file(
                    authority.as_ref(),
                    || !cancelled.load(Ordering::Acquire) && ingress.job_current(id),
                    FilePump::read_reserved(&mut job, permit, &budget),
                )
                .await
            }
            .await;
            Ready::Read(job, result)
        });
        (work, task)
    }
}
