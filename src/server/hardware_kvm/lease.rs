use super::input::Input;
use std::collections::VecDeque;

const MAX_PENDING: usize = 32;

#[derive(Default)]
pub(super) struct Lease {
    owner: Option<i32>,
    needs_neutral: bool,
    pending: VecDeque<(i32, Input)>,
}

pub(super) enum Enqueue {
    Accepted,
    Inactive,
    Overflow,
}

impl Lease {
    pub fn owns(&self, id: i32) -> bool {
        self.owner == Some(id)
    }

    pub fn grant(&mut self, id: i32) -> bool {
        if self.owner.is_some() || self.needs_neutral {
            return false;
        }
        self.owner = Some(id);
        true
    }

    pub fn owner(&self) -> Option<i32> {
        self.owner
    }

    pub fn revoke(&mut self, id: i32) -> bool {
        if !self.owns(id) {
            return false;
        }
        self.owner = None;
        self.pending.clear();
        self.needs_neutral = true;
        true
    }

    pub fn needs_neutral(&self) -> bool {
        self.needs_neutral
    }

    pub fn confirm_neutral(&mut self) {
        self.needs_neutral = false;
    }

    pub fn enqueue(&mut self, id: i32, input: Input) -> Enqueue {
        if !self.owns(id) {
            return Enqueue::Inactive;
        }
        if matches!(input, Input::ReleaseAll) {
            self.pending.clear();
        } else if input.is_absolute_move()
            && self
                .pending
                .back()
                .is_some_and(|(owner, tail)| *owner == id && tail.is_absolute_move())
        {
            self.pending.pop_back();
        }
        if self.pending.len() >= MAX_PENDING {
            self.revoke(id);
            return Enqueue::Overflow;
        }
        self.pending.push_back((id, input));
        Enqueue::Accepted
    }

    pub fn dequeue(&mut self) -> Option<(i32, Input)> {
        let (id, input) = self.pending.pop_front()?;
        self.owns(id).then_some((id, input))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_second_controller_and_disables_queued_input_before_release() {
        let mut lease = Lease::default();
        assert!(lease.grant(1));
        assert!(!lease.grant(2));
        let key = Input::Key {
            usage: 0x0007_0004,
            down: true,
        };
        assert!(matches!(lease.enqueue(2, key), Enqueue::Inactive));
        for _ in 0..MAX_PENDING {
            assert!(matches!(lease.enqueue(1, key), Enqueue::Accepted));
        }
        assert!(matches!(lease.enqueue(1, key), Enqueue::Overflow));
        assert!(lease.needs_neutral());
        assert!(lease.dequeue().is_none());
        assert!(matches!(lease.enqueue(1, key), Enqueue::Inactive));
        assert!(!lease.grant(2));
        lease.confirm_neutral();
        assert!(lease.grant(2));
        assert!(lease.dequeue().is_none());
    }
}
