use super::{
    CmRequest, Grant, GrantedResult, HostIo, Operation, BLOCK_MAX, DESCRIPTOR_MAX, METADATA_MAX,
};
use crate::ipc::FS;
use base::message_proto::{FileEntry, FileTransferSendConfirmRequest};
use hbb_common::{
    anyhow::{ensure, Context},
    protobuf::Message as _,
    tokio::sync::oneshot,
    ResultType,
};
use std::mem::size_of;

struct Encoder<'a> {
    output: Option<&'a mut Vec<u8>>,
    size: usize,
}

impl Encoder<'_> {
    fn put(&mut self, bytes: &[u8]) -> ResultType<()> {
        self.size = self
            .size
            .checked_add(bytes.len())
            .filter(|n| *n <= METADATA_MAX)
            .context("CM file input too large")?;
        if let Some(out) = &mut self.output {
            out.extend_from_slice(bytes);
        }
        Ok(())
    }

    fn string(&mut self, text: &str) -> ResultType<()> {
        ensure!(
            text.len() <= DESCRIPTOR_MAX,
            "CM file path or error too large"
        );
        self.put(&u32::try_from(text.len())?.to_le_bytes())?;
        self.put(text.as_bytes())
    }

    fn flag(&mut self, value: bool) -> ResultType<()> {
        self.put(&[u8::from(value)])
    }
}

struct Decoder<'a>(&'a [u8]);

impl<'a> Decoder<'a> {
    fn bytes(&mut self, n: usize) -> ResultType<&'a [u8]> {
        ensure!(n <= self.0.len(), "Truncated CM file request");
        let (value, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(value)
    }
    fn u32(&mut self) -> ResultType<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into()?))
    }
    fn u64(&mut self) -> ResultType<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into()?))
    }
    fn flag(&mut self) -> ResultType<bool> {
        let value = self.bytes(1)?[0];
        ensure!(value <= 1, "Invalid CM file flag");
        Ok(value != 0)
    }
    fn string(&mut self) -> ResultType<String> {
        let n = self.u32()? as usize;
        ensure!(n <= DESCRIPTOR_MAX, "CM file path or error too large");
        Ok(std::str::from_utf8(self.bytes(n)?)?.to_owned())
    }
}

// A write job also constructs FileEntries for the validated manifest. Bound both
// representations before allocating the first vector, including empty names.
const MAX_WRITE_ENTRIES: usize =
    METADATA_MAX / (size_of::<FileEntry>() + size_of::<(String, u64)>());

fn confirm(bytes: &[u8]) -> ResultType<FileTransferSendConfirmRequest> {
    ensure!(bytes.len() <= DESCRIPTOR_MAX, "Oversized file confirmation");
    let request = FileTransferSendConfirmRequest::parse_from_bytes(bytes)?;
    ensure!(request.union.is_some(), "Missing file confirmation");
    Ok(request)
}

fn encode(
    command: &FS,
    connection: i32,
    encoder: &mut Encoder<'_>,
) -> ResultType<(Operation, i32, i32)> {
    let linked = |id: i32| -> ResultType<()> {
        ensure!(
            id == connection,
            "File request belongs to a different connection"
        );
        Ok(())
    };
    Ok(match command {
        FS::ReadDir {
            dir,
            include_hidden,
        }
        | FS::ReadEmptyDirs {
            dir,
            include_hidden,
        } => {
            encoder.string(dir)?;
            encoder.flag(*include_hidden)?;
            (
                if matches!(command, FS::ReadDir { .. }) {
                    Operation::List
                } else {
                    Operation::EmptyDirs
                },
                0,
                -1,
            )
        }
        FS::ReadAllFiles {
            path,
            id,
            include_hidden,
            conn_id,
        } => {
            linked(*conn_id)?;
            encoder.string(path)?;
            encoder.flag(*include_hidden)?;
            (Operation::RecursiveList, *id, -1)
        }
        FS::ReadFile {
            path,
            id,
            file_num,
            include_hidden,
            conn_id,
            overwrite_detection,
            ..
        } => {
            linked(*conn_id)?;
            encoder.string(path)?;
            encoder.flag(*include_hidden)?;
            encoder.flag(*overwrite_detection)?;
            (Operation::OpenRead, *id, *file_num)
        }
        #[cfg(windows)]
        FS::OpenWindowedRead {
            conn_id,
            id,
            path,
            include_hidden,
        } => {
            linked(*conn_id)?;
            encoder.string(path)?;
            encoder.flag(*include_hidden)?;
            (Operation::OpenWindow, *id, 0)
        }
        #[cfg(windows)]
        FS::NextReadWindow {
            conn_id,
            id,
            written_blocks,
        } => {
            linked(*conn_id)?;
            encoder.put(&written_blocks.to_le_bytes())?;
            (Operation::NextWindow, *id, 0)
        }
        #[cfg(windows)]
        FS::StopWindowedRead { conn_id, id } => {
            linked(*conn_id)?;
            (Operation::StopWindow, *id, 0)
        }
        FS::NewWrite {
            path,
            id,
            file_num,
            files,
            overwrite_detection,
            total_size,
            conn_id,
        } => {
            linked(*conn_id)?;
            ensure!(
                files.len() <= MAX_WRITE_ENTRIES,
                "CM file manifest too large"
            );
            encoder.string(path)?;
            encoder.flag(*overwrite_detection)?;
            encoder.put(&total_size.to_le_bytes())?;
            encoder.put(&u32::try_from(files.len())?.to_le_bytes())?;
            for (name, time) in files {
                encoder.string(name)?;
                encoder.put(&time.to_le_bytes())?;
            }
            (Operation::NewWrite, *id, *file_num)
        }
        FS::WriteBlock {
            id,
            file_num,
            data,
            compressed,
        } => {
            ensure!(
                data.len() <= base::fs::FILE_BLOCK_SIZE,
                "CM file block too large"
            );
            encoder.flag(*compressed)?;
            encoder.put(data)?;
            (Operation::WriteBlock, *id, *file_num)
        }
        FS::WriteDone { id, file_num } => (Operation::WriteDone, *id, *file_num),
        FS::WriteError { id, file_num, err } => {
            encoder.string(err)?;
            (Operation::WriteError, *id, *file_num)
        }
        FS::WriteOffset {
            id,
            file_num,
            offset_blk,
        } => {
            encoder.put(&offset_blk.to_le_bytes())?;
            (Operation::WriteOffset, *id, *file_num)
        }
        FS::CheckDigest {
            id,
            file_num,
            file_size,
            last_modified,
            is_upload,
            is_resume,
        } => {
            encoder.put(&file_size.to_le_bytes())?;
            encoder.put(&last_modified.to_le_bytes())?;
            encoder.flag(*is_upload)?;
            encoder.flag(*is_resume)?;
            (Operation::CheckDigest, *id, *file_num)
        }
        FS::SendConfirm(bytes) => {
            let req = confirm(bytes)?;
            encoder.put(bytes)?;
            (Operation::Confirm, req.id, req.file_num)
        }
        FS::SendConfirmForRead {
            id,
            file_num,
            skip,
            offset_blk,
            conn_id,
        } => {
            linked(*conn_id)?;
            encoder.flag(*skip)?;
            encoder.put(&offset_blk.to_le_bytes())?;
            (Operation::ConfirmRead, *id, *file_num)
        }
        FS::CancelWrite { id } => (Operation::CancelWrite, *id, 0),
        FS::CancelRead { id, conn_id } => {
            linked(*conn_id)?;
            (Operation::CancelRead, *id, 0)
        }
        FS::CreateDir { path, id } => {
            encoder.string(path)?;
            (Operation::CreateDir, *id, 0)
        }
        FS::Rename { id, path, new_name } => {
            encoder.string(path)?;
            encoder.string(new_name)?;
            (Operation::Rename, *id, 0)
        }
        FS::RemoveDir {
            path,
            id,
            recursive,
        } => {
            encoder.string(path)?;
            encoder.flag(*recursive)?;
            (Operation::RemoveDir, *id, 0)
        }
        FS::RemoveFile { path, id, file_num } => {
            encoder.string(path)?;
            (Operation::RemoveFile, *id, *file_num)
        }
    })
}

#[cfg(test)]
pub(super) fn fixture_input(command: &FS, connection: i32) -> (Operation, i32, i32, Vec<u8>) {
    let mut bytes = Vec::new();
    let (operation, job, file) = encode(
        command,
        connection,
        &mut Encoder {
            size: 0,
            output: Some(&mut bytes),
        },
    )
    .unwrap();
    (operation, job, file, bytes)
}

impl HostIo {
    pub(crate) fn try_fs(
        &mut self,
        command: &FS,
    ) -> ResultType<(Grant, oneshot::Receiver<GrantedResult>)> {
        let connection = self.probe.binding.connection;
        let mut count = Encoder {
            size: 0,
            output: None,
        };
        let (operation, job, file) = encode(command, connection, &mut count)?;
        self.try_grant(operation, job, file, count.size, || {
            let mut bytes = Vec::with_capacity(count.size);
            encode(
                command,
                connection,
                &mut Encoder {
                    size: 0,
                    output: Some(&mut bytes),
                },
            )?;
            Ok(bytes)
        })
    }

    pub(crate) fn try_read_step(
        &mut self,
        job: i32,
        file: i32,
    ) -> ResultType<(Grant, oneshot::Receiver<GrantedResult>)> {
        self.try_grant(Operation::ReadStep, job, file, 0, || Ok(Vec::new()))
    }
}

impl CmRequest {
    pub(crate) fn decode_fs(&self) -> ResultType<Option<FS>> {
        let grant = self.grant;
        let id = grant.job;
        let file_num = grant.file;
        let conn_id = grant.binding.connection;
        let mut input = Decoder(&self.bytes);
        let request = match grant.operation {
            Operation::ReadStep => {
                ensure!(input.0.is_empty(), "Unexpected file read step input");
                return Ok(None);
            }
            Operation::List => FS::ReadDir {
                dir: input.string()?,
                include_hidden: input.flag()?,
            },
            Operation::EmptyDirs => FS::ReadEmptyDirs {
                dir: input.string()?,
                include_hidden: input.flag()?,
            },
            Operation::RecursiveList => FS::ReadAllFiles {
                path: input.string()?,
                id,
                include_hidden: input.flag()?,
                conn_id,
            },
            Operation::OpenRead => FS::ReadFile {
                path: input.string()?,
                id,
                file_num,
                include_hidden: input.flag()?,
                overwrite_detection: input.flag()?,
                pipelined: false,
                conn_id,
            },
            #[cfg(windows)]
            Operation::OpenWindow => FS::OpenWindowedRead {
                id,
                conn_id,
                path: input.string()?,
                include_hidden: input.flag()?,
            },
            #[cfg(windows)]
            Operation::NextWindow => FS::NextReadWindow {
                id,
                conn_id,
                written_blocks: input.u64()?,
            },
            #[cfg(windows)]
            Operation::StopWindow => FS::StopWindowedRead { id, conn_id },
            #[cfg(not(windows))]
            Operation::OpenWindow | Operation::NextWindow | Operation::StopWindow => {
                hbb_common::bail!("Windowed file delegation unavailable")
            }
            Operation::NewWrite => {
                let path = input.string()?;
                let overwrite_detection = input.flag()?;
                let total_size = input.u64()?;
                let count = input.u32()? as usize;
                ensure!(
                    count <= MAX_WRITE_ENTRIES && count <= input.0.len() / 12,
                    "CM file manifest exceeds its staging allowance"
                );
                let mut files = Vec::with_capacity(count);
                for _ in 0..count {
                    files.push((input.string()?, input.u64()?));
                }
                FS::NewWrite {
                    path,
                    id,
                    file_num,
                    files,
                    overwrite_detection,
                    total_size,
                    conn_id,
                }
            }
            Operation::WriteBlock => {
                let compressed = input.flag()?;
                ensure!(
                    input.0.len() <= base::fs::FILE_BLOCK_SIZE && self.bytes.len() <= BLOCK_MAX,
                    "Oversized CM file block"
                );
                FS::WriteBlock {
                    id,
                    file_num,
                    data: bytes::Bytes::copy_from_slice(input.bytes(input.0.len())?),
                    compressed,
                }
            }
            Operation::WriteDone => FS::WriteDone { id, file_num },
            Operation::WriteError => FS::WriteError {
                id,
                file_num,
                err: input.string()?,
            },
            Operation::WriteOffset => FS::WriteOffset {
                id,
                file_num,
                offset_blk: input.u32()?,
            },
            Operation::CheckDigest => FS::CheckDigest {
                id,
                file_num,
                file_size: input.u64()?,
                last_modified: input.u64()?,
                is_upload: input.flag()?,
                is_resume: input.flag()?,
            },
            Operation::Confirm => {
                let bytes = input.bytes(input.0.len())?;
                let request = confirm(bytes)?;
                ensure!(
                    request.id == id && request.file_num == file_num,
                    "File confirmation grant mismatch"
                );
                FS::SendConfirm(bytes.to_vec())
            }
            Operation::ConfirmRead => FS::SendConfirmForRead {
                id,
                file_num,
                skip: input.flag()?,
                offset_blk: input.u32()?,
                conn_id,
            },
            Operation::CancelWrite => FS::CancelWrite { id },
            Operation::CancelRead => FS::CancelRead { id, conn_id },
            Operation::CreateDir => FS::CreateDir {
                id,
                path: input.string()?,
            },
            Operation::Rename => FS::Rename {
                id,
                path: input.string()?,
                new_name: input.string()?,
            },
            Operation::RemoveDir => FS::RemoveDir {
                id,
                path: input.string()?,
                recursive: input.flag()?,
            },
            Operation::RemoveFile => FS::RemoveFile {
                id,
                file_num,
                path: input.string()?,
            },
        };
        ensure!(input.0.is_empty(), "Trailing CM file request bytes");
        Ok(Some(request))
    }
}
