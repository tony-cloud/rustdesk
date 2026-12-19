use base::{
    fs::{self, DataSource, JobType, TransferJob},
    message_proto::{
        file_action::Union as Action, file_response::Union as Response,
        file_transfer_send_confirm_request::Union as Confirm, *,
    },
};
use hbb_common::{
    anyhow::Context, bail, config::READ_TIMEOUT, futures::FutureExt, tokio, ResultType, Stream,
};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_ENTRIES: usize = 2048;
const MAX_NAMES: usize = 256 * 1024;
const MAX_DEPTH: usize = 32;

pub(super) enum Command {
    List(String),
    Get(String, PathBuf),
    Put(PathBuf, String),
    Mkdir(String),
    Rename(String, String),
    Remove(String),
}

impl Command {
    pub(super) fn parse(args: &[String]) -> ResultType<Self> {
        if args.iter().any(String::is_empty) {
            bail!("File paths cannot be empty");
        }
        Ok(match args {
            [op] if op == "list" => Self::List(String::new()),
            [op, path] if op == "list" => Self::List(path.clone()),
            [op, path, local] if op == "get" => Self::Get(path.clone(), local.into()),
            [op, local, path] if op == "put" => Self::Put(local.into(), path.clone()),
            [op, path] if op == "mkdir" => Self::Mkdir(path.clone()),
            [op, path, name] if op == "rename" => {
                validate_name(name, false)?;
                Self::Rename(path.clone(), name.clone())
            }
            [op, path] if op == "remove" => Self::Remove(path.clone()),
            _ => bail!("Expected list [REMOTE], get REMOTE LOCAL, put LOCAL REMOTE, mkdir REMOTE, rename REMOTE NEW_NAME or remove REMOTE"),
        })
    }
}

pub(super) fn validate_name(name: &str, windows: bool) -> ResultType<()> {
    if matches!(name, "" | "." | "..")
        || name.contains(['/', '\\', ':'])
        || name.contains(char::is_control)
    {
        bail!("Unsafe file name {name:?}");
    }
    if windows {
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        if name.ends_with(['.', ' '])
            || name.contains(['<', '>', '"', '|', '?', '*'])
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || matches!(
                stem.strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT")),
                Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
            )
        {
            bail!("Unsafe Windows file name {name:?}");
        }
    }
    Ok(())
}

fn check_local(path: &Path) -> ResultType<Option<FileType>> {
    let mut current = PathBuf::new();
    let mut kind = None;
    for component in path.components() {
        current.push(component);
        #[cfg(windows)]
        if let std::path::Component::Normal(name) = component {
            validate_name(name.to_str().context("Invalid Windows path")?, true)?;
        }
        kind = match current.symlink_metadata() {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        bail!("Refusing to follow a reparse point at {current:?}");
                    }
                }
                if meta.is_dir() {
                    Some(FileType::Dir)
                } else if meta.is_file() {
                    Some(FileType::File)
                } else {
                    bail!("Expected a regular file or directory at {current:?}");
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
    }
    Ok(kind)
}

fn event(msg: Option<message::Union>) -> ResultType<Option<message::Union>> {
    match msg {
        Some(message::Union::FileResponse(ref response)) => match &response.union {
            Some(Response::Error(err)) => bail!("Host file error: {:?}", err.error),
            Some(Response::WindowedReadSupported(_)) => Ok(None),
            _ => Ok(msg),
        },
        Some(message::Union::FileAction(_)) => Ok(msg),
        _ => Ok(None),
    }
}

async fn next(peer: &mut Stream) -> ResultType<message::Union> {
    tokio::time::timeout(Duration::from_millis(READ_TIMEOUT), async {
        loop {
            if let Some(msg) = event(super::receive(peer).await?)? {
                break Ok(msg);
            }
        }
    })
    .await
    .context("Timed out waiting for the host's file response")?
}

async fn response(peer: &mut Stream) -> ResultType<Response> {
    match next(peer).await? {
        message::Union::FileResponse(reply) => reply.union.context("Empty file response"),
        _ => bail!("Expected a file response"),
    }
}

async fn action(peer: &mut Stream, op: Action) -> ResultType<()> {
    let mut msg = Message::new();
    msg.set_file_action(FileAction {
        union: Some(op),
        ..Default::default()
    });
    peer.send(&msg).await
}

async fn done(peer: &mut Stream, id: i32, file_num: i32) -> ResultType<()> {
    match response(peer).await? {
        Response::Done(d) if d.id == id && d.file_num == file_num => Ok(()),
        _ => bail!("Expected file operation confirmation"),
    }
}

async fn listing(
    peer: &mut Stream,
    path: Option<&str>,
    windows: bool,
) -> ResultType<FileDirectory> {
    if let Some(path) = path {
        action(
            peer,
            Action::ReadDir(ReadDir {
                path: path.to_owned(),
                include_hidden: true,
                ..Default::default()
            }),
        )
        .await?;
    }
    let Response::Dir(dir) = response(peer).await? else {
        bail!("Expected a directory listing");
    };
    if dir.id != 0 || path.is_some_and(|p| dir.path != p) {
        bail!("Unexpected directory listing");
    }
    if dir.entries.len() > MAX_ENTRIES
        || dir.entries.iter().map(|e| e.name.len()).sum::<usize>() > MAX_NAMES
    {
        bail!("Directory too large. Select a smaller directory");
    }
    fs::download::validate_listing(&dir.entries, windows).context("Invalid directory listing")?;
    Ok(dir)
}

fn print_dir(dir: FileDirectory) -> ResultType<()> {
    let entries = dir
        .entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "name": e.name, "type": format!("{:?}", e.entry_type.enum_value_or_default()),
                "size": e.size, "modified_time": e.modified_time, "hidden": e.is_hidden
            })
        })
        .collect::<Vec<_>>();
    writeln!(
        io::stdout().lock(),
        "{}",
        serde_json::json!({"path": dir.path, "entries": entries})
    )?;
    Ok(())
}

fn lookup<'a>(dir: &'a FileDirectory, name: &str, windows: bool) -> Option<&'a FileEntry> {
    dir.entries
        .iter()
        .find(|e| e.name == name || (windows && e.name.eq_ignore_ascii_case(name)))
}

fn absent(dir: &FileDirectory, name: &str, platform: &str) -> ResultType<()> {
    // The protocol reports the OS, but not whether the destination volume folds case.
    let ignore_case = ["Windows", "Mac OS", "macOS"]
        .iter()
        .any(|os| platform.eq_ignore_ascii_case(os));
    fn fold(name: &str) -> impl Iterator<Item = char> + '_ {
        name.chars()
            .flat_map(char::to_lowercase)
            .flat_map(char::to_uppercase)
    }
    for candidate in [
        name.to_owned(),
        format!("{name}.download"),
        format!("{name}.digest"),
    ] {
        if dir.entries.iter().any(|entry| {
            entry.name == candidate || (ignore_case && fold(&candidate).eq(fold(&entry.name)))
        }) {
            bail!("Remote destination or staging file already exists: {candidate:?}");
        }
    }
    Ok(())
}

async fn mkdir(peer: &mut Stream, path: &str) -> ResultType<()> {
    let id = fs::get_next_job_id();
    action(
        peer,
        Action::Create(FileDirCreate {
            id,
            path: path.to_owned(),
            ..Default::default()
        }),
    )
    .await?;
    done(peer, id, 0).await
}

pub(super) async fn run(peer: &mut Stream, info: &PeerInfo, command: Command) -> ResultType<()> {
    peer.set_max_packet_length(1024 * 1024);
    let windows = info.platform.eq_ignore_ascii_case("Windows");
    // Login supplies an unsolicited directory, also with ID zero. Consume it before ReadDir.
    let home = listing(peer, None, windows).await?;
    let remote = match &command {
        Command::List(path) if path.is_empty() || path == "." => return print_dir(home),
        Command::List(path)
        | Command::Get(path, _)
        | Command::Put(_, path)
        | Command::Mkdir(path)
        | Command::Rename(path, _)
        | Command::Remove(path) => path,
    };
    let normalize = |s: &str| {
        if windows {
            s.replace('\\', "/")
        } else {
            s.to_owned()
        }
    };
    let remote = normalize(remote);
    let absolute =
        if remote.starts_with('/') || (windows && remote.as_bytes().get(1) == Some(&b':')) {
            remote
        } else {
            format!("{}/{}", normalize(&home.path).trim_end_matches('/'), remote)
        };
    let (mut parent, relative) = if windows
        && matches!(absolute.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic())
    {
        (absolute[..3].to_owned(), &absolute[3..])
    } else {
        (
            "/".to_owned(),
            absolute.strip_prefix('/').context("Invalid remote path")?,
        )
    };
    let relative = relative.trim_end_matches('/');
    if matches!(command, Command::List(_)) && relative.is_empty() {
        return print_dir(listing(peer, Some(&parent), windows).await?);
    }
    if absolute.len() > 4096
        || relative.split('/').count() > MAX_DEPTH
        || (windows && parent == "/")
    {
        bail!("Invalid or oversized remote path");
    }
    let mut parts = relative.split('/').collect::<Vec<_>>();
    let name = parts.pop().context("Expected a remote name")?;
    validate_name(name, windows)?;
    for part in &parts {
        validate_name(part, windows)?;
    }
    let path = format!("{parent}{relative}");
    for part in parts {
        let dir = listing(peer, Some(&parent), windows).await?;
        match lookup(&dir, part, windows).map(|e| e.entry_type.enum_value()) {
            Some(Ok(FileType::Dir)) => parent.push_str(&format!("{part}/")),
            None if matches!(command, Command::Mkdir(_)) => return mkdir(peer, &path).await,
            _ => bail!("Remote parent {part:?} is missing or is not a regular directory"),
        }
    }
    let dir = listing(peer, Some(&parent), windows).await?;
    let kind = match lookup(&dir, name, windows).map(|e| e.entry_type.enum_value()) {
        Some(Ok(kind @ (FileType::File | FileType::Dir))) => Some(kind),
        None => None,
        _ => bail!("Expected a regular file or directory at {path:?}"),
    };
    let id = fs::get_next_job_id();
    let op = match command {
        Command::List(_) => return print_dir(listing(peer, Some(&path), windows).await?),
        Command::Mkdir(_) => return mkdir(peer, &path).await,
        Command::Get(_, local) => {
            let kind = kind.context("Remote source does not exist")?;
            return transfer(peer, &info.platform, local, path, kind, false).await;
        }
        Command::Put(local, _) => {
            absent(&dir, name, &info.platform)?;
            let kind = check_local(&local)?.context("Local source does not exist")?;
            return transfer(peer, &info.platform, local, path, kind, true).await;
        }
        Command::Rename(_, new_name) => {
            kind.context("Remote source does not exist")?;
            validate_name(&new_name, windows)?;
            absent(&dir, &new_name, &info.platform)?;
            Action::Rename(FileRename {
                id,
                path,
                new_name,
                ..Default::default()
            })
        }
        Command::Remove(_) => match kind.context("Remote source does not exist")? {
            FileType::Dir => Action::RemoveDir(FileRemoveDir {
                id,
                path,
                recursive: false,
                ..Default::default()
            }),
            _ => Action::RemoveFile(FileRemoveFile {
                id,
                path,
                ..Default::default()
            }),
        },
    };
    action(peer, op).await?;
    done(peer, id, 0).await
}

async fn transfer(
    peer: &mut Stream,
    platform: &str,
    local: PathBuf,
    remote: String,
    kind: FileType,
    upload: bool,
) -> ResultType<()> {
    let windows = platform.eq_ignore_ascii_case("Windows");
    // Use one regular-file job at a time. This also preserves empty directories and
    // keeps peer-supplied manifest paths out of local filesystem operations.
    let mut pending = vec![(local, remote, kind)];
    let mut count = 0;
    let mut names = 0;
    while let Some((local, remote, kind)) = pending.pop() {
        let local_kind = check_local(&local)?;
        if upload {
            if local_kind != Some(kind) {
                bail!("Local source changed: {local:?}");
            }
        } else if local_kind.is_some() {
            bail!("Local destination already exists: {local:?}");
        }
        if kind == FileType::File {
            if upload {
                upload_file(peer, &local, &remote, platform).await?;
            } else {
                download_file(peer, &local, &remote).await?;
            }
            continue;
        }
        let mut push = |name: String, kind: FileType| -> ResultType<()> {
            validate_name(&name, windows || cfg!(windows))?;
            if !matches!(kind, FileType::Dir | FileType::File) {
                bail!("Cannot transfer a link or special file: {name:?}");
            }
            let path = format!("{remote}/{name}");
            count += 1;
            names += path.len();
            if count > MAX_ENTRIES
                || names > MAX_NAMES
                || path.len() > 4096
                || path.split('/').skip(1).count() > MAX_DEPTH
            {
                bail!("Directory transfer exceeds host limits. Select a smaller directory");
            }
            pending.push((local.join(name), path, kind));
            Ok(())
        };
        if upload {
            let mut dir = tokio::fs::read_dir(&local).await?;
            mkdir(peer, &remote).await?;
            while let Some(entry) = dir.next_entry().await? {
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| hbb_common::anyhow::anyhow!("Expected a UTF-8 file name"))?;
                let kind = check_local(&entry.path())?.context("Local file disappeared")?;
                push(name, kind)?;
            }
        } else {
            let dir = listing(peer, Some(&remote), windows).await?;
            std::fs::create_dir_all(local.parent().context("Invalid destination")?)?;
            std::fs::create_dir(&local)?;
            for entry in dir.entries {
                let kind = entry
                    .entry_type
                    .enum_value()
                    .ok()
                    .context("Unknown remote file type")?;
                push(entry.name, kind)?;
            }
        }
    }
    Ok(())
}

struct Staging(PathBuf);

impl Staging {
    fn new(target: &Path) -> ResultType<Self> {
        let parent = target.parent().context("Invalid local destination")?;
        std::fs::create_dir_all(parent)?;
        let path = parent.join(format!(".tcdesk-{}", uuid::Uuid::new_v4()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!(
                "Could not remove the partial download at {:?}: {err}",
                self.0
            );
        }
    }
}

fn progress(last: &mut Instant, remote: &str, job: &TransferJob) {
    if last.elapsed() >= Duration::from_secs(1) {
        eprintln!(
            "{remote:?}  {} / {} bytes",
            job.finished_size(),
            job.total_size()
        );
        *last = Instant::now();
    }
}

async fn download_file(peer: &mut Stream, local: &Path, remote: &str) -> ResultType<()> {
    let id = fs::get_next_job_id();
    peer.send(&fs::new_send(
        id,
        JobType::Generic,
        remote.to_owned(),
        0,
        true,
    ))
    .await?;
    let Response::Dir(manifest) = response(peer).await? else {
        bail!("Expected a file manifest");
    };
    if manifest.id != id
        || manifest.path != remote
        || manifest.entries.len() != 1
        || !manifest.entries[0].name.is_empty()
        || manifest.entries[0].entry_type.enum_value() != Ok(FileType::File)
    {
        bail!("Expected a single regular file");
    }
    let Response::Digest(d) = response(peer).await? else {
        bail!("Expected a file digest");
    };
    if d.id != id || d.file_num != 0 || d.is_upload || d.file_size != manifest.entries[0].size {
        bail!("Unexpected file digest or changed source size");
    }
    let stage = Staging::new(local)?;
    let temp = stage.0.join("file");
    let mut job = TransferJob::new_write(
        id,
        JobType::Generic,
        remote.to_owned(),
        DataSource::FilePath(temp.clone()),
        0,
        true,
        true,
        true,
    )
    .with_files(manifest.entries)?;
    peer.send(&fs::new_send_confirm(FileTransferSendConfirmRequest {
        id,
        file_num: 0,
        union: Some(Confirm::OffsetBlk(0)),
        ..Default::default()
    }))
    .await?;
    let mut last = Instant::now();
    loop {
        let Response::Block(block) = response(peer).await? else {
            bail!("Expected a download block");
        };
        let eof = block.data.is_empty() && !block.compressed;
        let before = job.finished_size();
        job.write_bounded(block).await?;
        if job.finished_size() > d.file_size || (!eof && job.finished_size() == before) {
            bail!("Invalid download block size");
        }
        if eof {
            break;
        }
        progress(&mut last, remote, &job);
    }
    if job.finished_size() != d.file_size {
        bail!("Incomplete download");
    }
    done(peer, id, 1).await?;
    job.finish_download()?;
    drop(job);
    // Publishing a hard link fails atomically if another process created the destination.
    std::fs::hard_link(&temp, local)
        .with_context(|| format!("Cannot publish download at {local:?}"))?;
    eprintln!("Downloaded {remote:?} ({} bytes)", d.file_size);
    Ok(())
}

async fn upload_file(
    peer: &mut Stream,
    local: &Path,
    remote: &str,
    platform: &str,
) -> ResultType<()> {
    let windows = platform.eq_ignore_ascii_case("Windows");
    let id = fs::get_next_job_id();
    let (parent, name) = remote.rsplit_once('/').context("Invalid remote target")?;
    let parent = format!("{parent}/");
    let dir = listing(peer, Some(&parent), windows).await?;
    absent(&dir, name, platform)?;
    let mut job = TransferJob::new_windowed_read(id, fs::get_string(local), true).await?;
    let size = job.total_size();
    peer.send(&fs::new_receive(
        id,
        remote.to_owned(),
        0,
        job.files().clone(),
        size,
    ))
    .await?;
    let mut msg = Message::new();
    let mut response = FileResponse::new();
    response.set_digest(FileTransferDigest {
        id,
        file_size: size,
        last_modified: job.files()[0].modified_time,
        ..Default::default()
    });
    msg.set_file_response(response);
    peer.send(&msg).await?;
    match next(peer).await? {
        message::Union::FileAction(action)
            if matches!(action.union,
            Some(Action::SendConfirm(ref c)) if c.id == id && c.file_num == 0
                && matches!(c.union, Some(Confirm::OffsetBlk(0) | Confirm::Skip(false)))) => {}
        message::Union::FileResponse(fr) if fr.has_digest() => {
            bail!("Remote destination already exists")
        }
        _ => bail!("Host did not approve a new upload"),
    }
    let mut blocks = 0;
    let mut last = Instant::now();
    loop {
        // Process host errors and keepalives between blocks, never during an encrypted write.
        if let Some(bytes) = peer.next().now_or_never() {
            let bytes = bytes.context("Host disconnected")??;
            if event(super::handle_message(peer, &bytes).await?)?.is_some() {
                bail!("Unexpected reply during upload");
            }
        }
        let window = job
            .read_window
            .as_mut()
            .context("Missing file read window")?;
        if !window.available() {
            window.grant(blocks)?;
        }
        let block = job
            .read()
            .await?
            .context("Source closed before end of file")?;
        let eof = block.data.is_empty();
        peer.send(&fs::new_block(block)).await?;
        if eof {
            break;
        }
        blocks += 1;
        progress(&mut last, remote, &job);
    }
    peer.send(&fs::new_done(id, 1)).await?;
    done(peer, id, 1).await?;
    // The desktop host can acknowledge Done even if its final rename failed.
    let dir = listing(peer, Some(&parent), windows).await?;
    if !lookup(&dir, name, windows)
        .is_some_and(|e| e.entry_type.enum_value() == Ok(FileType::File) && e.size == size)
    {
        bail!("Host did not publish the expected file at {remote:?}");
    }
    eprintln!("Uploaded {remote:?} ({size} bytes)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::{protobuf::Message as _, tcp::FramedStream};

    fn streams() -> (Stream, Stream) {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let addr = "127.0.0.1:0".parse().unwrap();
        (
            Stream::Tcp(FramedStream::from(a, addr)),
            Stream::Tcp(FramedStream::from(b, addr)),
        )
    }

    async fn read(peer: &mut Stream) -> Message {
        let bytes = peer.next_timeout(3000).await.unwrap().unwrap();
        Message::parse_from_bytes(&bytes).unwrap()
    }

    #[tokio::test]
    async fn download_requires_complete_file_and_never_replaces_an_existing_target() {
        let root = Staging::new(&std::env::temp_dir().join("target")).unwrap();
        let target = root.0.join("item");
        for data in [b"abc".as_slice(), b"abcd", b"next"] {
            let (mut client, mut host) = streams();
            let serve = async {
                let id = read(&mut host).await.file_action().send().id;
                let file = FileEntry {
                    entry_type: FileType::File.into(),
                    size: 4,
                    ..Default::default()
                };
                host.send(&fs::new_dir(id, "/item".into(), vec![file]))
                    .await
                    .unwrap();
                let mut msg = Message::new();
                let mut fr = FileResponse::new();
                fr.set_digest(FileTransferDigest {
                    id,
                    file_size: 4,
                    ..Default::default()
                });
                msg.set_file_response(fr);
                host.send(&msg).await.unwrap();
                assert!(read(&mut host).await.file_action().has_send_confirm());
                for chunk in [data, b""] {
                    host.send(&fs::new_block(FileTransferBlock {
                        id,
                        data: chunk.to_vec().into(),
                        ..Default::default()
                    }))
                    .await
                    .unwrap();
                }
                host.send(&fs::new_done(id, 1)).await.unwrap();
            };
            let (result, ()) = tokio::join!(download_file(&mut client, &target, "/item"), serve);
            assert_eq!(result.is_ok(), data == b"abcd", "{result:?}");
            if data.len() == 4 {
                assert_eq!(std::fs::read(&target).unwrap(), b"abcd");
            } else {
                assert!(!target.exists());
            }
        }
    }

    #[tokio::test]
    async fn upload_waits_for_the_host_to_publish_the_file() {
        let root = Staging::new(&std::env::temp_dir().join("target")).unwrap();
        let source = root.0.join("empty");
        std::fs::write(&source, []).unwrap();
        let (mut client, mut host) = streams();
        let serve = async {
            assert!(read(&mut host).await.file_action().has_read_dir());
            host.send(&fs::new_dir(0, "/".into(), vec![]))
                .await
                .unwrap();
            let id = read(&mut host).await.file_action().receive().id;
            assert!(read(&mut host).await.file_response().has_digest());
            host.send(&fs::new_send_confirm(FileTransferSendConfirmRequest {
                id,
                union: Some(Confirm::OffsetBlk(0)),
                ..Default::default()
            }))
            .await
            .unwrap();
            let block = read(&mut host).await;
            assert!(
                block.file_response().has_block() && block.file_response().block().data.is_empty()
            );
            assert_eq!(read(&mut host).await.file_response().done().file_num, 1);
            host.send(&fs::new_error(id, "Upload denied", 0))
                .await
                .unwrap();
        };
        let (result, ()) =
            tokio::join!(upload_file(&mut client, &source, "/empty", "Linux"), serve);
        assert!(result.unwrap_err().to_string().contains("Upload denied"));
    }

    #[test]
    fn destinations_and_staging_names_reject_case_aliases_on_mac_and_windows() {
        for (name, existing) in [
            ("report", "REPORT"),
            ("résumé", "RÉSUMÉ.DOWNLOAD"),
            ("straße", "STRASSE.DIGEST"),
        ] {
            let dir = FileDirectory {
                entries: vec![FileEntry {
                    name: existing.into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            assert!(absent(&dir, name, "Mac OS").is_err());
            assert!(absent(&dir, name, "Windows").is_err());
            assert!(absent(&dir, name, "Linux").is_ok());
        }
    }

    #[test]
    fn rename_accepts_only_a_single_new_name() {
        for name in ["..", "/target", "../target", r"..\target", "a:b"] {
            assert!(Command::parse(&["rename".into(), "file".into(), name.into()]).is_err());
        }
    }
}
