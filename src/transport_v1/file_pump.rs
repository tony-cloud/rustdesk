use super::session::{RecordBudget, RecordClass, RecordPermit, ReserveError};
use base::{
    fs::{self, TransferJob, FILE_BLOCK_SIZE},
    message_proto::{FileResponse, FileTransferDigest, Message},
};
use hbb_common::{protobuf::Message as _, ResultType};
use std::sync::Arc;

// Covers the block's integer fields, length prefixes and the two enclosing messages.
const PLAINTEXT_BOUND: usize = FILE_BLOCK_SIZE + 64;

pub(crate) struct FileRecord {
    pub(crate) permit: RecordPermit,
    pub(crate) message: Message,
    pub(crate) receipt: FileReceipt,
}

struct Step {
    job_id: i32,
    // An empty string marks successful completion. Per-file errors can leave a job running.
    terminal: Option<String>,
}

#[derive(Clone)]
pub(crate) struct FileReceipt(Arc<Step>);

impl FileReceipt {
    pub(crate) fn job_id(&self) -> i32 {
        self.0.job_id
    }
}

/// The owner keeps job IDs unique and calls `cancel` before removing or replacing a job
/// outside `flushed`, including removal on a peer error.
#[derive(Default)]
pub(crate) struct FilePump {
    pending: Option<FileReceipt>,
}

impl FilePump {
    pub(crate) async fn next(
        &mut self,
        jobs: &mut [TransferJob],
        budget: &RecordBudget,
    ) -> ResultType<Option<FileRecord>> {
        if self.pending.is_some() {
            return Ok(None);
        }
        let Some(job) = jobs.iter_mut().find(|job| {
            !job.is_last_job
                && job.read_eligible()
                && (!job.file_is_waiting() || job.file_confirmed())
        }) else {
            return Ok(None);
        };
        // read() can hold its source and zstd's destination allocation at the same time.
        let retained = FILE_BLOCK_SIZE + zstd::zstd_safe::compress_bound(FILE_BLOCK_SIZE) + 64;
        let permit = match budget.try_reserve(RecordClass::Ordinary, retained, PLAINTEXT_BOUND) {
            Ok(permit) => permit,
            Err(ReserveError::Full) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let (message, terminal) = read_one(job).await?;
        budget.check_open()?;
        if message.compute_size() > PLAINTEXT_BOUND as u64 {
            return Err(ReserveError::TooLarge.into());
        }
        let receipt = FileReceipt(Arc::new(Step {
            job_id: job.id(),
            terminal,
        }));
        self.pending = Some(receipt.clone());
        Ok(Some(FileRecord {
            permit,
            message,
            receipt,
        }))
    }

    pub(crate) fn current(&self, receipt: &FileReceipt) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.0, &receipt.0))
    }

    pub(crate) fn cancel(&mut self, id: i32) {
        if self
            .pending
            .as_ref()
            .is_some_and(|step| step.job_id() == id)
        {
            self.pending = None;
        }
    }

    /// Only the writer's successful flush receipt can retire the terminal job.
    pub(crate) fn flushed(
        &mut self,
        receipt: &FileReceipt,
        jobs: &mut Vec<TransferJob>,
    ) -> Option<String> {
        if !self.current(receipt) {
            return None;
        }
        self.pending = None;
        let error = receipt.0.terminal.as_ref()?;
        let job = fs::remove_job(receipt.job_id(), jobs)?;
        Some(fs::serialize_transfer_job(
            &job,
            error.is_empty(),
            false,
            error,
        ))
    }
}

async fn read_one(job: &mut TransferJob) -> ResultType<(Message, Option<String>)> {
    // A negotiated read already owns the open file described by its header.
    if job.read_window.is_none() {
        let file_num = job.file_num();
        match job.init_data_stream_for_cm().await {
            Ok(Some((last_modified, file_size))) => {
                let mut response = FileResponse::new();
                response.set_digest(FileTransferDigest {
                    id: job.id(),
                    file_num: job.file_num(),
                    last_modified,
                    file_size,
                    is_resume: job.is_resume,
                    ..Default::default()
                });
                let mut message = Message::new();
                message.set_file_response(response);
                return Ok((message, None));
            }
            Ok(None) => {}
            Err(error) => {
                // An unopened file may already have been skipped. A digest error on the
                // same open file would repeat indefinitely and prevent later jobs from running.
                let terminal = (job.file_num() == file_num).then(|| error.to_string());
                return Ok((fs::new_error(job.id(), error, job.file_num()), terminal));
            }
        }
    }
    match job.read().await {
        Ok(Some(block)) => Ok((fs::new_block(block), None)),
        Ok(None) if job.job_completed() => {
            let error = job.job_error().unwrap_or_default();
            let message = if error.is_empty() {
                fs::new_done(job.id(), job.file_num())
            } else {
                fs::new_error(job.id(), &error, job.file_num())
            };
            Ok((message, Some(error)))
        }
        Ok(None) => hbb_common::anyhow::bail!("File job returned no record after admission"),
        Err(error) => {
            let message = fs::new_error(job.id(), &error, job.file_num());
            Ok((message, job.read_window.as_ref().map(|_| error.to_string())))
        }
    }
}
