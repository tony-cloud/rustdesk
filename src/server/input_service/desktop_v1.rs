use crate::transport_v1::{
    desktop_cm::Control, desktop_ingress::MAX_CONTROL_PLAINTEXT, desktop_io::DesktopEgress,
    session::RecordPermit,
};
use base::message_proto::{key_event, message, KeyEvent, Message, MouseEvent, PointerDeviceEvent};
use hbb_common::{
    anyhow::{anyhow, bail, ensure},
    protobuf::Message as _,
    tokio::sync::mpsc,
    ResultType,
};
use std::mem::size_of;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::{in_dispatch, submit_virtual};

enum Input {
    Key(KeyEvent, bool),
    Mouse(MouseEvent),
    Pointer(PointerDeviceEvent),
}

struct Job {
    input: Input,
    _permit: RecordPermit,
}

pub(crate) const fn native_input_supported() -> bool {
    cfg!(target_os = "macos")
}

pub(crate) struct InputOwner {
    egress: DesktopEgress,
    jobs: mpsc::Sender<Job>,
    #[cfg(target_os = "macos")]
    native: std::sync::Arc<macos::Native>,
}

impl InputOwner {
    pub(crate) fn prepare(
        egress: DesktopEgress,
        cm: Control,
        conn: i32,
        seat: u32,
        generation: u64,
    ) -> ResultType<Self> {
        #[cfg(target_os = "macos")]
        {
            ensure!(
                cm.matches_owner(conn, seat, generation)
                    && cm.permits_keyboard()
                    && crate::platform::is_process_trusted(false),
                "Selected macOS input needs its authorized seat and Accessibility permission"
            );
            let (jobs, receiver) = mpsc::channel(64);
            let native = macos::Native::start(&egress, cm, conn, seat, generation, receiver);
            Ok(Self {
                egress,
                jobs,
                native,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (egress, cm, conn, seat, generation);
            bail!("Selected desktop input has no fenced native backend on this platform")
        }
    }

    pub(crate) fn reserve(&self, message: &Message) -> ResultType<RecordPermit> {
        let wire = usize::try_from(message.compute_size())?;
        ensure!(wire <= MAX_CONTROL_PLAINTEXT, "Desktop input is too large");
        let extra = match &message.union {
            Some(message::Union::KeyEvent(event)) => {
                let text = match &event.union {
                    Some(key_event::Union::Seq(text)) => text.capacity(),
                    _ => 0,
                };
                // Enigo may split a text event into a vector of grapheme slices.
                text.checked_mul(1 + 2 * size_of::<&str>())
                    .and_then(|text| {
                        text.checked_add(event.modifiers.capacity() * size_of::<i32>())
                    })
                    .ok_or_else(|| anyhow!("Desktop key event is too large"))?
            }
            Some(message::Union::MouseEvent(event)) => {
                event.modifiers.capacity() * size_of::<i32>()
            }
            Some(message::Union::PointerDeviceEvent(event)) => {
                event.modifiers.capacity() * size_of::<i32>()
            }
            _ => bail!("Expected desktop input"),
        };
        let retained = wire
            .checked_add(extra)
            .and_then(|n| n.checked_add(size_of::<Job>()))
            .ok_or_else(|| anyhow!("Desktop input is too large"))?;
        Ok(self.egress.try_reserve(retained, wire)?)
    }

    pub(crate) fn key(&self, permit: RecordPermit, key: KeyEvent, press: bool) -> ResultType<()> {
        use base::message_proto::KeyboardMode;
        if matches!(
            key.mode.enum_value(),
            Ok(KeyboardMode::Map | KeyboardMode::Translate)
        ) && matches!(key.union, Some(key_event::Union::Chr(code)) if code > u8::MAX as u32)
        {
            bail!("Desktop input exceeds the macOS keycode range");
        }
        self.send(permit, Input::Key(key, press))
    }

    pub(crate) fn mouse(
        &self,
        permit: RecordPermit,
        event: MouseEvent,
        simulate: bool,
        show_cursor: bool,
    ) -> ResultType<()> {
        ensure!(
            simulate && !show_cursor,
            "Selected desktop has no whiteboard owner"
        );
        if matches!(
            event.mask & super::MOUSE_TYPE_MASK,
            super::MOUSE_TYPE_WHEEL | super::MOUSE_TYPE_TRACKPAD
        ) {
            ensure!(
                event.x.unsigned_abs() <= 1024 && event.y.unsigned_abs() <= 1024,
                "Desktop scroll exceeds the per-event limit"
            );
        }
        self.send(permit, Input::Mouse(event))
    }

    pub(crate) fn pointer(
        &self,
        permit: RecordPermit,
        event: PointerDeviceEvent,
    ) -> ResultType<()> {
        self.send(permit, Input::Pointer(event))
    }

    pub(crate) async fn finish(self) -> ResultType<()> {
        #[cfg(target_os = "macos")]
        self.native.finish().await?;
        Ok(())
    }

    fn send(&self, permit: RecordPermit, input: Input) -> ResultType<()> {
        self.egress.check_current()?;
        self.jobs
            .try_send(Job {
                input,
                _permit: permit,
            })
            .map_err(|_| anyhow!("Selected desktop input queue is unavailable"))
    }
}

#[cfg(target_os = "macos")]
impl Drop for InputOwner {
    fn drop(&mut self) {
        self.native.close();
    }
}
