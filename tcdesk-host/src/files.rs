mod root;

use base::{
    fs::{self, FILE_BLOCK_SIZE},
    message_proto::{
        file_action::Union as Action, file_response::Union as Response,
        file_transfer_send_confirm_request::Union as Confirm, file_transfer_send_request,
        login_request, message, FileEntry, FileResponse, FileTransferBlock, FileTransferDigest,
        FileTransferReceiveRequest, FileTransferSendConfirmRequest, FileTransferSendRequest,
        FileType, LoginRequest, Message, ReadEmptyDirsResponse, TestDelay,
    },
};
use hbb_common::{anyhow::anyhow, bail, protobuf::Message as _, ResultType, Stream};
use root::{Root, Staging};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    time::{Duration, Instant},
};
use tokio::task::spawn_blocking;

const MAX_JOBS: usize = 8;

pub async fn run(
    stream: &mut Stream,
    request: &LoginRequest,
    settings: &crate::Settings,
) -> ResultType<()> {
    let Some(login_request::Union::FileTransfer(login)) = &request.union else {
        bail!("Expected file transfer login");
    };
    let path = settings
        .file_root
        .clone()
        .ok_or_else(|| anyhow!("File transfers disabled"))?;
    let mut session = Session {
        root: spawn_blocking(move || Root::open(&path)).await??,
        uploads: HashMap::new(),
        downloads: HashMap::new(),
    };
    let mut initial = Some((login.dir.clone(), login.show_hidden));
    let mut last_send = Instant::now();
    stream.set_max_packet_length(root::MAX_NAMES + FILE_BLOCK_SIZE);
    loop {
        let ready = session
            .downloads
            .iter()
            .find_map(|(&id, job)| (!matches!(job.source, Source::Waiting(_))).then_some(id));
        let event = if let Some((path, hidden)) = initial.take() {
            Event::Initial(path, hidden)
        } else if let Some(id) = ready {
            // Only race a receive against the next block. Neither a write to disk
            // nor an encrypted send can safely be cancelled halfway through.
            tokio::select! {
                biased;
                frame = stream.next() => {
                    let data = frame.ok_or_else(|| anyhow!("File session closed"))??;
                    if data.is_empty() {
                        continue;
                    }
                    let msg = Message::parse_from_bytes(&data)?;
                    if let Some(message::Union::TestDelay(t)) = &msg.union {
                        if t.from_client {
                            stream.send(&msg).await?;
                        }
                        continue;
                    }
                    Event::Input(msg)
                }
                _ = std::future::ready(()) => Event::Download(id),
            }
        } else {
            Event::Input(crate::session::next(stream).await?)
        };
        let (state, reply) = spawn_blocking(move || {
            let reply = session.handle(event);
            (session, reply)
        })
        .await?;
        session = state;
        if let Some(msg) = reply {
            stream.send(&msg).await?;
            last_send = Instant::now();
        } else if last_send.elapsed() >= Duration::from_secs(5) {
            // A continuous upload never reaches the idle heartbeat. The viewer
            // times out after 30 seconds without any incoming packets.
            let mut ping = Message::new();
            ping.set_test_delay(TestDelay::new());
            stream.send(&ping).await?;
            last_send = Instant::now();
        }
    }
}

enum Event {
    Initial(String, bool),
    Input(Message),
    Download(i32),
}

struct Session {
    root: Root,
    uploads: HashMap<i32, Upload>,
    downloads: HashMap<i32, Download>,
}

fn response(union: Response) -> Message {
    let mut msg = Message::new();
    msg.set_file_response(FileResponse {
        union: Some(union),
        ..Default::default()
    });
    msg
}

impl Session {
    fn listing(&self, path: String, hidden: bool) -> ResultType<Message> {
        let scan = self.root.scan(&path, hidden, false)?;
        let path = if path.is_empty() {
            "/".to_owned()
        } else {
            path
        };
        Ok(fs::new_dir(0, path, scan.files))
    }

    fn cancel(&mut self, id: i32) {
        self.uploads.remove(&id);
        self.downloads.remove(&id);
    }

    fn handle(&mut self, event: Event) -> Option<Message> {
        let (id, result) = match event {
            Event::Initial(path, hidden) => (
                0,
                self.listing(path, hidden)
                    .or_else(|_| self.listing("/".into(), hidden))
                    .map(Some),
            ),
            Event::Download(id) => (id, self.next_block(id).map(Some)),
            Event::Input(msg) => match msg.union? {
                message::Union::FileAction(action) => match action.union? {
                    Action::ReadDir(r) => (0, self.listing(r.path, r.include_hidden).map(Some)),
                    Action::ReadEmptyDirs(r) => (
                        0,
                        self.root.scan(&r.path, r.include_hidden, true).map(|scan| {
                            Some(response(Response::EmptyDirs(ReadEmptyDirsResponse {
                                path: r.path,
                                empty_dirs: scan.empty,
                                ..Default::default()
                            })))
                        }),
                    ),
                    Action::Send(r) => (r.id, self.send(r).map(Some)),
                    Action::Receive(r) => (r.id, self.receive(r).map(|_| None)),
                    Action::SendConfirm(r) => (r.id, self.confirm(r).map(|_| None)),
                    Action::Cancel(c) => {
                        self.cancel(c.id);
                        return None;
                    }
                    Action::Create(c) => (
                        c.id,
                        self.root
                            .mkdir(&c.path)
                            .map(|_| Some(fs::new_done(c.id, 0))),
                    ),
                    other => {
                        let id = match other {
                            Action::AllFiles(r) => r.id,
                            Action::RemoveDir(r) => r.id,
                            Action::RemoveFile(r) => r.id,
                            Action::Rename(r) => r.id,
                            Action::OpenWindowedRead(r) => r.id,
                            Action::NextReadWindow(r) => r.id,
                            _ => 0,
                        };
                        return Some(fs::new_error(
                            id,
                            "File operation disabled on this host",
                            -1,
                        ));
                    }
                },
                message::Union::FileResponse(reply) => match reply.union? {
                    Response::Digest(d) => (d.id, self.digest(d).map(Some)),
                    Response::Block(b) => (b.id, self.block(b).map(|_| None)),
                    Response::Done(d) => (d.id, self.finish(d.id, d.file_num).map(Some)),
                    Response::Error(e) => {
                        self.cancel(e.id);
                        return None;
                    }
                    _ => return None,
                },
                _ => return None,
            },
        };
        result.unwrap_or_else(|err| {
            self.cancel(id);
            Some(fs::new_error(id, err, -1))
        })
    }

    fn check_id(&self, id: i32) -> ResultType<()> {
        if id <= 0 || self.uploads.contains_key(&id) || self.downloads.contains_key(&id) {
            bail!("Invalid transfer ID");
        }
        if self.uploads.len() + self.downloads.len() >= MAX_JOBS {
            bail!("Too many transfers. Retry after an active transfer finishes.");
        }
        Ok(())
    }

    fn receive(&mut self, request: FileTransferReceiveRequest) -> ResultType<()> {
        self.check_id(request.id)?;
        if request.file_num != 0 || request.files.len() > root::MAX_ENTRIES {
            bail!(
                "Start a new upload with at most {} files",
                root::MAX_ENTRIES
            );
        }
        root::validate(request.path.trim_matches('/'))?;
        let mut names = 0;
        for file in &request.files {
            names += file.name.len();
            if names > root::MAX_NAMES || file.entry_type.enum_value() != Ok(FileType::File) {
                bail!("Invalid upload file list");
            }
            if !file.name.is_empty() || request.files.len() != 1 {
                root::validate(&file.name)?;
            }
        }
        self.uploads.insert(
            request.id,
            Upload {
                path: request.path,
                files: request.files,
                index: 0,
                stage: None,
                written: 0,
            },
        );
        Ok(())
    }

    fn digest(&mut self, d: FileTransferDigest) -> ResultType<Message> {
        let job = self
            .uploads
            .get_mut(&d.id)
            .ok_or_else(|| anyhow!("Unknown upload"))?;
        if d.file_num != job.index || job.stage.is_some() {
            bail!("Unexpected file digest");
        }
        let file = job
            .files
            .get(job.index as usize)
            .ok_or_else(|| anyhow!("Invalid file number"))?;
        if file.size != d.file_size {
            bail!("Source file size changed");
        }
        job.stage = Some(self.root.stage(&job.path, &file.name)?);
        Ok(fs::new_send_confirm(FileTransferSendConfirmRequest {
            id: d.id,
            file_num: d.file_num,
            union: Some(Confirm::OffsetBlk(0)),
            ..Default::default()
        }))
    }

    fn block(&mut self, block: FileTransferBlock) -> ResultType<()> {
        let job = self
            .uploads
            .get_mut(&block.id)
            .ok_or_else(|| anyhow!("Unknown upload"))?;
        if job.index != block.file_num || block.data.len() > FILE_BLOCK_SIZE {
            bail!("Invalid upload block");
        }
        let stage = job
            .stage
            .as_mut()
            .ok_or_else(|| anyhow!("Missing file digest"))?;
        let file = &job.files[job.index as usize];
        if block.data.is_empty() && !block.compressed {
            if file.size != job.written {
                bail!("Incomplete upload");
            }
            let stage = job.stage.take().ok_or_else(|| anyhow!("Missing upload"))?;
            stage.publish(file.modified_time)?;
            job.index += 1;
            job.written = 0;
            return Ok(());
        }
        let decoded;
        let data = if block.compressed {
            decoded = zstd::bulk::decompress(&block.data, FILE_BLOCK_SIZE)?;
            decoded.as_slice()
        } else {
            block.data.as_ref()
        };
        if data.is_empty() || data.len() as u64 > file.size - job.written {
            bail!("Upload exceeds declared file size");
        }
        stage.file.write_all(data)?;
        job.written += data.len() as u64;
        Ok(())
    }

    fn finish(&mut self, id: i32, file_num: i32) -> ResultType<Message> {
        let job = self
            .uploads
            .remove(&id)
            .ok_or_else(|| anyhow!("Unknown upload"))?;
        if job.index as usize != job.files.len() || job.index != file_num {
            bail!("Incomplete upload");
        }
        Ok(fs::new_done(id, file_num))
    }

    fn send(&mut self, request: FileTransferSendRequest) -> ResultType<Message> {
        self.check_id(request.id)?;
        if request.file_type.enum_value() != Ok(file_transfer_send_request::FileType::Generic) {
            bail!("Only regular files can be downloaded");
        }
        if request.file_num != 0 {
            bail!("Cannot resume by file number. Start a new download.");
        }
        let files = self
            .root
            .scan(&request.path, request.include_hidden, true)?
            .files;
        self.downloads.insert(
            request.id,
            Download {
                path: request.path.clone(),
                files: files.clone(),
                index: 0,
                source: Source::Next,
            },
        );
        Ok(fs::new_dir(request.id, request.path, files))
    }

    fn confirm(&mut self, request: FileTransferSendConfirmRequest) -> ResultType<()> {
        let job = self
            .downloads
            .get_mut(&request.id)
            .ok_or_else(|| anyhow!("Unknown download"))?;
        let Source::Waiting(mut file) = std::mem::replace(&mut job.source, Source::Next) else {
            bail!("Unexpected download confirmation");
        };
        if request.file_num != job.index {
            bail!("Invalid file number");
        }
        let offset = match request.union {
            Some(Confirm::Skip(true)) => {
                job.index += 1;
                return Ok(());
            }
            Some(Confirm::Skip(false)) => 0,
            Some(Confirm::OffsetBlk(offset)) => u64::from(offset),
            _ => bail!("Invalid download confirmation"),
        };
        let size = job.files[job.index as usize].size;
        if offset > size {
            bail!("Invalid download offset");
        }
        file.seek(SeekFrom::Start(offset))?;
        job.source = Source::Reading(file, size - offset);
        Ok(())
    }

    fn next_block(&mut self, id: i32) -> ResultType<Message> {
        let job = self
            .downloads
            .get_mut(&id)
            .ok_or_else(|| anyhow!("Unknown download"))?;
        let file_num = job.index;
        let Some(entry) = job.files.get(file_num as usize) else {
            self.downloads.remove(&id);
            return Ok(fs::new_done(id, file_num));
        };
        match &mut job.source {
            Source::Next => {
                let file = self.root.read(&job.path, &entry.name)?;
                if file.metadata()?.len() != entry.size {
                    bail!("Source file size changed");
                }
                job.source = Source::Waiting(file);
                Ok(response(Response::Digest(FileTransferDigest {
                    id,
                    file_num,
                    file_size: entry.size,
                    last_modified: entry.modified_time,
                    ..Default::default()
                })))
            }
            Source::Reading(file, remaining) => {
                let mut data = vec![0; (*remaining).min(FILE_BLOCK_SIZE as u64) as usize];
                if data.is_empty() {
                    job.index += 1;
                    job.source = Source::Next;
                } else {
                    file.read_exact(&mut data)?;
                    *remaining -= data.len() as u64;
                }
                Ok(fs::new_block(FileTransferBlock {
                    id,
                    file_num,
                    data: data.into(),
                    ..Default::default()
                }))
            }
            Source::Waiting(_) => bail!("Waiting for download confirmation"),
        }
    }
}

struct Upload {
    path: String,
    files: Vec<FileEntry>,
    index: i32,
    stage: Option<Staging>,
    written: u64,
}

struct Download {
    path: String,
    files: Vec<FileEntry>,
    index: i32,
    source: Source,
}

enum Source {
    Next,
    Waiting(File),
    Reading(File, u64),
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
