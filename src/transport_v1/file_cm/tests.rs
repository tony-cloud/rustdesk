use super::*;
use crate::{ipc::FS, transport_v1::file_ipc::tests::CmFixture, ui_cm_interface::Client};
use base::message_proto::{file_response::Union as FileReply, Message};
use hbb_common::{protobuf::Message as _, tokio::sync::mpsc};
use std::path::PathBuf;

#[derive(Clone)]
struct Observer(mpsc::UnboundedSender<String>);

impl InvokeUiCM for Observer {
    fn add_connection(&self, _: &Client) {}
    fn remove_connection(&self, _: i32, _: bool) {}
    fn new_message(&self, _: i32, _: String) {}
    fn change_theme(&self, _: String) {}
    fn change_language(&self) {}
    fn show_elevation(&self, _: bool) {}
    fn update_voice_call_state(&self, _: &Client) {}
    fn file_transfer_log(&self, action: &str, data: &str) {
        assert_eq!(action, "transfer");
        self.0.send(data.to_owned()).unwrap();
    }
}

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            log::warn!("Could not remove CM test directory: {error}");
        }
    }
}

async fn result(host: &mut CmFixture, expected: Grant, kind: ResultKind) -> Option<FileReply> {
    let (grant, actual, body) = host.result().await;
    assert_eq!(grant, expected);
    assert_eq!(actual, kind);
    if kind == ResultKind::None {
        assert!(body.is_empty());
        return None;
    }
    Message::parse_from_bytes(&body)
        .unwrap()
        .take_file_response()
        .union
}

#[tokio::test]
async fn delegated_read_survives_stale_cancellation_and_retires_on_flush() {
    let dir = TestDir(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
    std::fs::create_dir(&dir.0).unwrap();
    let path = dir.0.join("test.txt");
    std::fs::write(&path, b"abc").unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut host, mut cm) = CmFixture::new().await;
        let control = cm.control.clone();
        let (logs, mut events) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut ui = ConnectionManager { ui_handler: Observer(logs) };
            drive(&mut cm, &mut ui, &mut None).await.unwrap()
        });

        let listing = host.request(&FS::ReadDir {
            dir: dir.0.to_str().unwrap().to_owned(),
            include_hidden: false,
        }).await;
        let Some(FileReply::Dir(directory)) =
            result(&mut host, listing, ResultKind::Directory).await else { panic!("expected directory") };
        assert_eq!(directory.id, 0);
        assert_eq!(directory.entries[0].name, "test.txt");
        host.release(listing, Disposition::Flushed).await;

        let read = FS::ReadFile {
            path: path.to_str().unwrap().to_owned(),
            id: 11,
            file_num: 0,
            include_hidden: false,
            conn_id: listing.connection(),
            overwrite_detection: true,
            pipelined: false,
        };
        let old = host.request(&read).await;
        assert!(matches!(result(&mut host, old, ResultKind::Directory).await, Some(FileReply::Dir(_))));
        host.release(old, Disposition::Flushed).await;
        host.cancel_job(old).await;
        let replacement = host.request(&read).await;
        assert!(matches!(result(&mut host, replacement, ResultKind::Directory).await, Some(FileReply::Dir(_))));
        host.release(replacement, Disposition::Flushed).await;
        host.cancel_job(old).await;

        let digest = host.step(11, 0).await;
        assert!(matches!(result(&mut host, digest, ResultKind::Digest).await, Some(FileReply::Digest(d)) if d.file_size == 3));
        host.release(digest, Disposition::Flushed).await;
        let confirmation = host.request(&FS::SendConfirmForRead {
            id: 11,
            file_num: 0,
            skip: false,
            offset_blk: 0,
            conn_id: listing.connection(),
        }).await;
        result(&mut host, confirmation, ResultKind::None).await;
        host.release(confirmation, Disposition::Discarded).await;

        let bytes = host.step(11, 0).await;
        assert!(matches!(result(&mut host, bytes, ResultKind::Block).await, Some(FileReply::Block(b)) if b.data.as_ref() == b"abc"));
        host.release(bytes, Disposition::Flushed).await;
        let boundary = host.step(11, 0).await;
        assert!(matches!(result(&mut host, boundary, ResultKind::Block).await, Some(FileReply::Block(b)) if b.data.is_empty()));
        host.release(boundary, Disposition::Flushed).await;

        let done = host.step(11, 1).await;
        assert!(matches!(result(&mut host, done, ResultKind::Done).await, Some(FileReply::Done(d)) if d.file_num == 1));
        let completed = |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap()["done"] == true;
        while let Ok(log) = events.try_recv() {
            assert!(!completed(&log));
        }
        host.release(done, Disposition::Flushed).await;
        loop {
            if completed(&events.recv().await.unwrap()) {
                break;
            }
        }

        control.abort(CloseReason::Peer);
        assert_eq!(task.await.unwrap(), CloseReason::Peer);
    }).await.unwrap();
}
