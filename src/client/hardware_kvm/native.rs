use base::message_proto::{hardware_kvm_input, message, HardwareKvmInput, Message};
use hbb_common::tokio::sync::Notify;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

const MAX_INPUT: usize = 32;

pub struct NativeRound {
    pub(crate) id: u32,
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Default)]
struct State {
    phase: Phase,
    input: VecDeque<Message>,
    priority: Option<Priority>,
    rendered: bool,
    receipt: u32,
    software_credit: Option<u32>,
    texture_kind: Option<bool>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Negotiating,
    Viewing,
    Controlling,
    Closed,
}

enum Priority {
    Release,
    Close { release: bool },
}

pub(in crate::client) enum Output {
    Input(Message),
    Close { release: bool },
}

#[derive(Default)]
pub(crate) struct NativeSession(Mutex<Option<Arc<NativeRound>>>);

impl NativeSession {
    pub(in crate::client) fn begin(&self, id: u32) -> Arc<NativeRound> {
        let mut current = self.0.lock().unwrap();
        if let Some(previous) = current.take() {
            previous.close();
        }
        let round = Arc::new(NativeRound::new(id));
        *current = Some(round.clone());
        round
    }

    pub(crate) fn round(&self, id: u32) -> Option<Arc<NativeRound>> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .filter(|round| round.id == id)
            .cloned()
    }

    pub(crate) fn close(&self) -> Option<u32> {
        let current = self.0.lock().unwrap();
        let round = current.as_ref()?;
        round.close();
        Some(round.id)
    }
}

impl NativeRound {
    pub(crate) fn new(id: u32) -> Self {
        Self {
            id,
            state: Mutex::default(),
            wake: Notify::new(),
        }
    }

    pub(in crate::client) fn set_live(&self, controlling: bool) {
        let mut state = self.state.lock().unwrap();
        if state.phase == Phase::Closed {
            return;
        }
        state.phase = if controlling {
            Phase::Controlling
        } else {
            Phase::Viewing
        };
        if !controlling {
            state.input.clear();
            state.priority = None;
        }
    }

    pub(crate) fn push(&self, message: Message) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.phase != Phase::Controlling || !state.rendered {
            return false;
        }
        let input = message.hardware_kvm_input();
        if matches!(
            input.union,
            Some(hardware_kvm_input::Union::ReleaseAll(true))
        ) {
            state.input.clear();
            state.priority = Some(Priority::Release);
        } else {
            if is_absolute_move(input)
                && state
                    .input
                    .back()
                    .is_some_and(|m| is_absolute_move(m.hardware_kvm_input()))
            {
                state.input.pop_back();
            }
            if state.input.len() == MAX_INPUT {
                state.seal(Some(Priority::Close { release: true }));
                self.wake.notify_one();
                return true;
            } else {
                state.input.push_back(message);
            }
        }
        self.wake.notify_one();
        false
    }

    pub(crate) fn close(&self) {
        let mut state = self.state.lock().unwrap();
        if !matches!(state.priority, Some(Priority::Close { .. })) {
            let release = state.phase == Phase::Controlling && state.rendered;
            state.seal(Some(Priority::Close { release }));
            self.wake.notify_one();
        }
    }

    pub(crate) fn retire(&self) {
        self.state.lock().unwrap().seal(None);
    }

    pub(in crate::client) async fn ready(&self) {
        self.wake.notified().await;
    }

    pub(in crate::client) fn next(&self) -> Option<Output> {
        let mut state = self.state.lock().unwrap();
        let next = match state.priority.take() {
            Some(Priority::Release) => Some(Output::Input(release_all())),
            Some(Priority::Close { release }) => Some(Output::Close { release }),
            None => state.input.pop_front().map(Output::Input),
        };
        if !state.input.is_empty() {
            self.wake.notify_one();
        }
        next
    }

    pub(crate) fn frame_ready(&self, receipt: u32) {
        let mut state = self.state.lock().unwrap();
        if state.can_publish() && receipt > 0 && receipt <= state.receipt {
            state.rendered = true;
        }
    }

    pub(crate) fn frame_done(&self, receipt: u32) {
        let mut state = self.state.lock().unwrap();
        if state.software_credit == Some(receipt) {
            state.software_credit = None;
        }
    }

    pub(crate) fn offer_software(&self, offer: impl FnOnce(u32) -> bool) {
        let mut state = self.state.lock().unwrap();
        if !state.can_publish() || state.software_credit.is_some() {
            return;
        }
        let Some(receipt) = state.receipt.checked_add(1) else {
            return;
        };
        if offer(receipt) {
            state.receipt = receipt;
            state.software_credit = Some(receipt);
            state.texture_kind = None;
        }
    }

    pub(crate) fn offer_texture(
        &self,
        gpu: bool,
        submit: impl FnOnce() -> bool,
        offer: impl FnOnce(u32) -> bool,
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        if !state.can_publish() || !submit() {
            return false;
        }
        if state.texture_kind != Some(gpu) {
            if let Some(receipt) = state.receipt.checked_add(1) {
                if offer(receipt) {
                    state.receipt = receipt;
                    state.texture_kind = Some(gpu);
                }
            }
        }
        true
    }
}

impl State {
    fn seal(&mut self, priority: Option<Priority>) {
        self.phase = Phase::Closed;
        self.input.clear();
        self.priority = priority;
        self.software_credit = None;
    }

    fn can_publish(&self) -> bool {
        matches!(self.phase, Phase::Viewing | Phase::Controlling)
    }
}

fn is_absolute_move(input: &HardwareKvmInput) -> bool {
    matches!(&input.union, Some(hardware_kvm_input::Union::Mouse(mouse)) if mouse.mask == 0)
}

pub(in crate::client) fn release_all() -> Message {
    Message {
        union: Some(message::Union::HardwareKvmInput(HardwareKvmInput {
            union: Some(hardware_kvm_input::Union::ReleaseAll(true)),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Message {
        super::super::input_message(&std::collections::HashMap::from([
            ("hardware_kvm".to_owned(), "key".to_owned()),
            ("usage".to_owned(), (0x0007_0004u32).to_string()),
            ("down".to_owned(), "1".to_owned()),
        ]))
        .unwrap()
    }

    #[test]
    fn hardware_kvm_round_release_and_overflow_discard_pending_input() {
        let round = NativeRound::new(1);
        round.set_live(true);
        round.push(key());
        assert!(round.next().is_none());
        round.offer_texture(false, || true, |receipt| receipt == 1);
        round.frame_ready(1);

        round.push(key());
        round.push(release_all());
        assert!(matches!(round.next(), Some(Output::Input(message)) if message == release_all()));
        assert!(round.next().is_none());

        for _ in 0..MAX_INPUT {
            assert!(!round.push(key()));
        }
        assert!(round.push(key()));
        assert!(matches!(
            round.next(),
            Some(Output::Close { release: true })
        ));
        round.push(key());
        assert!(round.next().is_none());
    }

    #[test]
    fn hardware_kvm_round_discards_obsolete_publication_and_receipts() {
        let session = NativeSession::default();
        let old = session.begin(1);
        old.set_live(true);
        old.offer_software(|receipt| receipt == 1);
        old.offer_software(|_| panic!("the previous decoded image still holds the credit"));

        let new = session.begin(2);
        new.set_live(true);
        assert!(session.round(1).is_none());
        old.frame_done(1);
        old.offer_software(|_| panic!("the old decoder still has a publication handle"));
        new.frame_ready(1);
        new.push(key());
        assert!(new.next().is_none());
    }
}
