//! Per-dispatch handoff for a macOS input owner that can be revoked mid-event.
use core_graphics::event::{CGEvent, CGEventType, EventField};
use std::cell::RefCell;

/// Physical state updated by this Quartz post. Text and motion have no held state.
#[derive(Clone, Copy)]
pub enum Transition {
    /// macOS virtual keycode and pressed state.
    Key(u16, bool),
    /// Quartz mouse button number and pressed state.
    Button(i64, bool),
}

type Sink = Box<dyn Fn(Option<Transition>, &dyn Fn()) -> bool>;

thread_local! {
    static SINK: RefCell<Option<Sink>> = RefCell::new(None);
}

struct Restore(Option<Sink>);

impl Drop for Restore {
    fn drop(&mut self) {
        SINK.replace(self.0.take());
    }
}

/// Use the owner's synchronous submission gate while preparing events on this thread.
pub fn with_event_post<T>(
    sink: impl Fn(Option<Transition>, &dyn Fn()) -> bool + 'static,
    work: impl FnOnce() -> T,
) -> T {
    let _restore = Restore(SINK.replace(Some(Box::new(sink))));
    work()
}

pub(crate) fn post(
    event: Option<&CGEvent>,
    key: Option<(u16, bool)>,
    submit: impl Fn(),
) -> Option<bool> {
    SINK.with_borrow(|sink| {
        let sink = sink.as_ref()?;
        let edge = key
            .map(|(code, down)| Transition::Key(code, down))
            .or_else(|| {
                let event = event?;
                let down = match event.get_type() {
                    CGEventType::LeftMouseDown
                    | CGEventType::RightMouseDown
                    | CGEventType::OtherMouseDown => true,
                    CGEventType::LeftMouseUp
                    | CGEventType::RightMouseUp
                    | CGEventType::OtherMouseUp => false,
                    _ => return None,
                };
                Some(Transition::Button(
                    event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER),
                    down,
                ))
            });
        Some(sink(edge, &submit))
    })
}
