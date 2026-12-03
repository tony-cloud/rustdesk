use super::{Input, Job};
use crate::{
    server::{
        input_service::{
            clear_relative_mouse_active, handle_key_, handle_mouse_simulation_, handle_pointer_,
            set_relative_mouse_active, Input as CursorInput, VirtualInputState, ENIGO, EXITING,
            LATEST_PEER_INPUT_CURSOR, QUEUE, VIRTUAL_INPUT_MTX, VIRTUAL_INPUT_STATE,
        },
        CLICK_TIME,
    },
    transport_v1::{desktop_cm::Control, desktop_io::DesktopEgress},
};
use base::message_proto::{ControlKey, KeyEvent, KeyboardMode, MouseEvent};
use enigo::{fenced_macos, Key, KeyboardControllable, MouseButton, MouseControllable};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    get_time,
    tokio::{
        self,
        sync::{mpsc, oneshot, watch},
    },
    ResultType,
};
use rdev::{EventType, Key as RdevKey, RawKey};
use std::{
    cell::RefCell,
    sync::{atomic::Ordering, Arc, Mutex},
    time::{Duration, Instant},
};

thread_local! {
    static DISPATCH: RefCell<Option<Arc<Native>>> = const { RefCell::new(None) };
}

struct Dispatch(Option<Arc<Native>>);

impl Drop for Dispatch {
    fn drop(&mut self) {
        DISPATCH.replace(self.0.take());
    }
}

pub(in crate::server::input_service) fn in_dispatch() -> bool {
    DISPATCH.with_borrow(Option::is_some)
}

#[derive(Clone, Copy)]
enum Source {
    Enigo,
    Virtual,
}

enum Edge {
    Key(u8, Source, bool),
    Button(usize, bool),
}

struct Held {
    keys: [Option<(Source, Instant)>; 256],
    buttons: [bool; 5],
}

impl Default for Held {
    fn default() -> Self {
        Self {
            keys: [None; 256],
            buttons: [false; 5],
        }
    }
}

impl Held {
    fn record(&mut self, edge: Edge, at: Instant) {
        match edge {
            Edge::Key(code, source, down) => {
                self.keys[usize::from(code)] = down.then_some((source, at))
            }
            Edge::Button(index, down) => self.buttons[index] = down,
        }
    }

    fn take_expired(&mut self, now: Instant) -> Self {
        let mut expired = Self::default();
        for (index, pressed) in self.keys.iter_mut().enumerate() {
            if pressed.is_some_and(|(_, at)| now.duration_since(at) >= Duration::from_secs(360)) {
                expired.keys[index] = pressed.take();
            }
        }
        expired
    }

    fn release(self) {
        for (code, press) in self.keys.into_iter().enumerate() {
            match press.map(|(source, _)| source) {
                Some(Source::Enigo) => ENIGO.lock().unwrap().key_up(Key::Raw(code as u16)),
                Some(Source::Virtual) => unsafe {
                    let _lock = VIRTUAL_INPUT_MTX.lock().unwrap();
                    if let Some(input) = VIRTUAL_INPUT_STATE.as_mut() {
                        let key = RdevKey::RawKey(RawKey::MacVirtualKeycode(code as _));
                        if let Err(err) = input.simulate(&EventType::KeyRelease(key)) {
                            hbb_common::log::warn!("Could not release desktop key {code}: {err}");
                        }
                        if code == usize::from(rdev::kVK_CapsLock) {
                            input.capslock_down = false;
                        }
                    }
                },
                None => {}
            }
        }
        for (held, button) in self.buttons.into_iter().zip([
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::Back,
            MouseButton::Forward,
        ]) {
            if held {
                ENIGO.lock().unwrap().mouse_up(button);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Cleanup {
    Active,
    Releasing,
    Released,
}

pub(super) struct Native {
    egress: DesktopEgress,
    cm: Control,
    conn: i32,
    seat: u32,
    generation: u64,
    held: Mutex<Option<Held>>,
    cleanup: watch::Sender<Cleanup>,
}

impl Native {
    pub(super) fn start(
        egress: &DesktopEgress,
        cm: Control,
        conn: i32,
        seat: u32,
        generation: u64,
        jobs: mpsc::Receiver<Job>,
    ) -> Arc<Self> {
        let (cleanup, mut retiring) = watch::channel(Cleanup::Active);
        let owner = Arc::new(Self {
            egress: egress.clone(),
            cm,
            conn,
            seat,
            generation,
            held: Mutex::new(Some(Held::default())),
            cleanup,
        });
        let worker = owner.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = retiring.wait_for(|state| *state != Cleanup::Active) => {}
                _ = worker.cm.terminal() => {}
                result = worker.run(jobs) => {
                    if let Err(error) = result {
                        hbb_common::log::trace!("Selected desktop input stopped: {error}");
                        worker.fail();
                    }
                }
            }
            worker.close();
        });
        owner
    }

    async fn run(self: &Arc<Self>, mut jobs: mpsc::Receiver<Job>) -> ResultType<()> {
        let mut watchdog = tokio::time::interval(Duration::from_secs(10));
        watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        watchdog.tick().await;
        loop {
            let mut job = tokio::select! {
                biased;
                _ = watchdog.tick() => {
                    let native = self.clone();
                    let (done, dispatched) = oneshot::channel();
                    QUEUE.exec_async(move || {
                        let expired = native.held.lock().unwrap().as_mut()
                            .map(|held| held.take_expired(Instant::now()));
                        if let Some(expired) = expired {
                            expired.release();
                        }
                        let _ = done.send(());
                    });
                    dispatched.await?;
                    continue;
                }
                next = jobs.recv() => {
                    let Some(job) = next else { break };
                    job
                }
            };
            let key = matches!(job.input, Input::Key(..));
            if let Input::Key(event, press) = &mut job.input {
                if !matches!(
                    event.mode.enum_value(),
                    Ok(KeyboardMode::Map | KeyboardMode::Translate)
                ) && event.control_key() == ControlKey::LockScreen
                {
                    // Use the same shortcut as lock_screen(). Its detached thread cannot
                    // carry this attachment's permit or order the shortcut with other input.
                    *event = KeyEvent::new();
                    event.set_chr('q' as u32);
                    event.modifiers = vec![ControlKey::Meta.into(), ControlKey::Control.into()];
                    *press = true;
                }
                event.press = false;
                if *press {
                    event.down = true;
                }
            }
            loop {
                let native = self.clone();
                let (done, dispatched) = oneshot::channel();
                QUEUE.exec_async(move || {
                    let result = native.dispatch(&mut job).map(|again| again.then_some(job));
                    let _ = done.send(result);
                });
                let next = dispatched.await??;
                if key {
                    tokio::time::sleep(Duration::from_millis(12)).await;
                }
                let Some(next) = next else { break };
                job = next;
            }
        }
        Ok(())
    }

    fn submit<T>(&self, edge: Option<Edge>, post: impl FnOnce() -> ResultType<T>) -> ResultType<T> {
        self.egress
            .authority()
            .with_current(|_| {
                self.cm
                    .with_keyboard_at_submission(self.conn, self.seat, self.generation, || {
                        let mut held = self.held.lock().unwrap();
                        let held = held.as_mut().context("Desktop input owner was retired")?;
                        let result = post()?;
                        if let Some(edge) = edge {
                            held.record(edge, Instant::now());
                        }
                        Ok(result)
                    })
            })
            .flatten()
            .context("Desktop keyboard grant was retired")?
    }

    fn dispatch(self: &Arc<Self>, job: &mut Job) -> ResultType<bool> {
        ensure!(!EXITING.load(Ordering::SeqCst), "Native input is exiting");
        self.submit(None, || Ok(()))?;
        // The base input worker normally initializes the virtual keyboard. A
        // selected-only host can reach its first event without starting that worker.
        unsafe {
            let _lock = VIRTUAL_INPUT_MTX.lock().unwrap();
            if VIRTUAL_INPUT_STATE.is_none() {
                VIRTUAL_INPUT_STATE = VirtualInputState::new();
            }
            ensure!(
                VIRTUAL_INPUT_STATE.is_some(),
                "macOS virtual input is unavailable"
            );
        }
        ensure!(
            ENIGO.lock().unwrap().event_source_available(),
            "macOS input source is unavailable"
        );
        let _dispatch = Dispatch(DISPATCH.replace(Some(self.clone())));
        let owner = self.clone();
        fenced_macos::with_event_post(
            move |transition, post| {
                let edge = match transition {
                    Some(fenced_macos::Transition::Key(code, down)) => match u8::try_from(code) {
                        Ok(code) => Some(Edge::Key(code, Source::Enigo, down)),
                        Err(_) => {
                            owner.fail();
                            return false;
                        }
                    },
                    Some(fenced_macos::Transition::Button(index @ 0..=4, down)) => {
                        Some(Edge::Button(index as usize, down))
                    }
                    Some(fenced_macos::Transition::Button(..)) => {
                        owner.fail();
                        return false;
                    }
                    None => None,
                };
                owner
                    .submit(edge, || {
                        post();
                        Ok(())
                    })
                    .is_ok()
            },
            || match &mut job.input {
                Input::Key(key, press) => {
                    let now = get_time();
                    self.submit(None, || {
                        CLICK_TIME.store(now, Ordering::SeqCst);
                        Ok(())
                    })?;
                    handle_key_(key);
                    let again = *press;
                    key.down = false;
                    *press = false;
                    Ok(again)
                }
                Input::Mouse(event) => {
                    self.mouse(event)?;
                    Ok(false)
                }
                Input::Pointer(event) => {
                    handle_pointer_(event, self.conn);
                    Ok(false)
                }
            },
        )
    }

    fn mouse(&self, event: &MouseEvent) -> ResultType<()> {
        use super::super::{MOUSE_TYPE_MASK, MOUSE_TYPE_MOVE, MOUSE_TYPE_MOVE_RELATIVE};
        let mode = event.mask & MOUSE_TYPE_MASK;
        if !matches!(mode, MOUSE_TYPE_MOVE | MOUSE_TYPE_MOVE_RELATIVE) {
            handle_mouse_simulation_(event, self.conn);
            return Ok(());
        }
        let relative = mode == MOUSE_TYPE_MOVE_RELATIVE;
        {
            let mut en = ENIGO.lock().unwrap();
            en.set_ignore_flags(super::super::enigo_ignore_flags());
            if relative {
                en.mouse_move_relative(
                    event.x.clamp(-10_000, 10_000),
                    event.y.clamp(-10_000, 10_000),
                );
            } else {
                en.mouse_move_to(event.x, event.y);
            }
        }
        let pos = if relative {
            crate::get_cursor_pos()
        } else {
            Some((event.x, event.y))
        };
        let time = get_time();
        self.submit(None, || {
            set_relative_mouse_active(self.conn, relative);
            if let Some((x, y)) = pos {
                *LATEST_PEER_INPUT_CURSOR.lock().unwrap() = CursorInput {
                    conn: self.conn,
                    x,
                    y,
                    time,
                };
            }
            Ok(())
        })
    }

    fn fail(&self) {
        if *self.cleanup.borrow() == Cleanup::Active {
            self.egress.retire();
        }
    }

    pub(super) async fn finish(&self) -> ResultType<()> {
        let mut cleanup = self.cleanup.subscribe();
        self.close();
        cleanup
            .wait_for(|state| *state == Cleanup::Released)
            .await?;
        Ok(())
    }

    pub(super) fn close(&self) {
        let held = {
            let mut held = self.held.lock().unwrap();
            let Some(held) = held.take() else { return };
            self.cleanup.send_replace(Cleanup::Releasing);
            held
        };
        let cleanup = self.cleanup.clone();
        let conn = self.conn;
        QUEUE.exec_async(move || {
            held.release();
            clear_relative_mouse_active(conn);
            cleanup.send_replace(Cleanup::Released);
        });
    }
}

pub(in crate::server::input_service) fn submit_virtual(
    event: &EventType,
    post: impl FnOnce() -> ResultType<()>,
) -> Option<ResultType<()>> {
    DISPATCH.with_borrow(|dispatch| {
        let owner = dispatch.as_ref()?;
        let (key, down) = match event {
            EventType::KeyPress(key) => (*key, true),
            EventType::KeyRelease(key) => (*key, false),
            _ => return Some(Err(anyhow!("Unexpected virtual input event"))),
        };
        let code = match key {
            RdevKey::RawKey(RawKey::MacVirtualKeycode(code)) => Some(code),
            _ => rdev::macos_keycode_from_key(key),
        };
        let result = code
            .and_then(|code| u8::try_from(code).ok())
            .context("Unsupported macOS virtual key")
            .and_then(|code| owner.submit(Some(Edge::Key(code, Source::Virtual, down)), post));
        if result.is_err() {
            owner.fail();
        }
        Some(result)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn timeout_and_teardown_release_only_outstanding_native_keys() {
        let mut held = Held::default();
        let first = Instant::now();
        held.record(Edge::Key(0, Source::Enigo, true), first);
        held.record(Edge::Key(0, Source::Enigo, false), first);
        held.record(Edge::Key(1, Source::Enigo, true), first);
        held.record(Edge::Key(56, Source::Enigo, true), first);
        held.record(
            Edge::Key(56, Source::Enigo, true),
            first + Duration::from_secs(20),
        );
        let releases = Rc::new(RefCell::new(Vec::new()));
        let observed = releases.clone();
        fenced_macos::with_event_post(
            move |edge, _post| {
                if let Some(fenced_macos::Transition::Key(code, down)) = edge {
                    observed.borrow_mut().push((code, down));
                }
                false
            },
            || {
                held.take_expired(first + Duration::from_secs(360))
                    .release();
                assert_eq!(&*releases.borrow(), &[(1, false)]);
                held.take_expired(first + Duration::from_secs(370))
                    .release();
                held.release();
            },
        );
        assert_eq!(&*releases.borrow(), &[(1, false), (56, false)]);
    }
}
