use super::*;
use base::message_proto::{FileAction, FileTransferCancel};
use std::{
    fs as disk,
    os::unix::fs::{symlink, DirBuilderExt},
    path::PathBuf,
};

fn fixture() -> (PathBuf, Session) {
    let path = std::env::temp_dir().join(format!("tcdesk-{}", hbb_common::uuid::Uuid::new_v4()));
    disk::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let root = Root::open(&path).unwrap();
    (
        path,
        Session {
            root,
            uploads: HashMap::new(),
            downloads: HashMap::new(),
        },
    )
}

fn start_upload(session: &mut Session, name: &str, size: u64) -> Message {
    let entry = FileEntry {
        entry_type: FileType::File.into(),
        size,
        ..Default::default()
    };
    let request = fs::new_receive(1, name.into(), 0, vec![entry], size);
    if let Some(error) = session.handle(Event::Input(request)) {
        return error;
    }
    session
        .handle(Event::Input(response(Response::Digest(
            FileTransferDigest {
                id: 1,
                file_size: size,
                ..Default::default()
            },
        ))))
        .unwrap()
}

#[test]
fn native_file_messages_round_trip_compressed_upload_and_download() {
    let (dir, mut session) = fixture();
    let bytes = vec![42; FILE_BLOCK_SIZE];
    let confirm = start_upload(&mut session, "/test.bin", bytes.len() as u64);
    assert!(confirm.file_action().has_send_confirm());
    let block = FileTransferBlock {
        id: 1,
        compressed: true,
        data: zstd::bulk::compress(&bytes, 1).unwrap().into(),
        ..Default::default()
    };
    assert!(session.handle(Event::Input(fs::new_block(block))).is_none());
    assert!(!dir.join("test.bin").exists());
    let eof = FileTransferBlock {
        id: 1,
        ..Default::default()
    };
    assert!(session.handle(Event::Input(fs::new_block(eof))).is_none());
    assert_eq!(
        session.handle(Event::Input(fs::new_done(1, 1))).unwrap(),
        fs::new_done(1, 1)
    );
    let listing = session
        .handle(Event::Initial(String::new(), false))
        .unwrap();
    assert_eq!(listing.file_response().dir().path, "/");
    assert_eq!(listing.file_response().dir().entries[0].name, "test.bin");

    let stale = fs::new_send(1, fs::JobType::Generic, "/".into(), 1, false);
    let rejected = session.handle(Event::Input(stale)).unwrap();
    assert!(rejected
        .file_response()
        .error()
        .error
        .contains("Start a new download"));

    let request = fs::new_send(1, fs::JobType::Generic, "/test.bin".into(), 0, false);
    let files = session.handle(Event::Input(request)).unwrap();
    assert_eq!(files.file_response().dir().entries[0].name, "");
    let digest = session.handle(Event::Download(1)).unwrap();
    assert_eq!(
        digest.file_response().digest().file_size,
        bytes.len() as u64
    );
    assert!(session.handle(Event::Input(confirm)).is_none());
    let data = session.handle(Event::Download(1)).unwrap();
    assert_eq!(data.file_response().block().data.as_ref(), bytes.as_slice());
    assert!(session
        .handle(Event::Download(1))
        .unwrap()
        .file_response()
        .block()
        .data
        .is_empty());
    assert_eq!(
        session.handle(Event::Download(1)).unwrap(),
        fs::new_done(1, 1)
    );
    disk::remove_dir_all(dir).unwrap();
}

#[test]
fn no_traversal_symlinks_or_replacement() {
    let (dir, mut session) = fixture();
    disk::write(dir.join("existing"), b"original").unwrap();
    symlink(dir.parent().unwrap(), dir.join("outside")).unwrap();
    for path in ["/../escape", "/outside/escape", "/existing"] {
        assert!(start_upload(&mut session, path, 1)
            .file_response()
            .has_error());
    }
    assert!(session.root.scan("/outside", true, false).is_err());
    assert!(session.root.read("/outside", "escape").is_err());
    assert!(session.root.stage("/folder", "/absolute").is_err());
    let upload = session.root.stage("/race", "").unwrap();
    disk::write(dir.join("race"), b"original").unwrap();
    assert!(upload.publish(0).is_err());
    assert_eq!(disk::read(dir.join("race")).unwrap(), b"original");
    disk::remove_dir_all(dir).unwrap();
}

#[test]
fn cancellation_and_oversized_blocks_remove_partial_uploads() {
    let (dir, mut session) = fixture();
    let size = FILE_BLOCK_SIZE + 1;
    assert!(start_upload(&mut session, "/cancel", size as u64).has_file_action());
    let mut action = FileAction::new();
    action.set_cancel(FileTransferCancel {
        id: 1,
        ..Default::default()
    });
    let mut cancel = Message::new();
    cancel.set_file_action(action);
    assert!(session.handle(Event::Input(cancel)).is_none());
    assert_eq!(disk::read_dir(&dir).unwrap().count(), 0);
    assert!(start_upload(&mut session, "/oversized", size as u64).has_file_action());
    let block = FileTransferBlock {
        id: 1,
        compressed: true,
        data: zstd::bulk::compress(&vec![0; size], 1).unwrap().into(),
        ..Default::default()
    };
    let error = session.handle(Event::Input(fs::new_block(block))).unwrap();
    assert!(error.file_response().has_error());
    assert_eq!(disk::read_dir(&dir).unwrap().count(), 0);
    disk::remove_dir_all(dir).unwrap();
}
