use super::{
    ch9329::{
        AbsolutePointer, AbsolutePosition, Ch9329, KeyboardReport, RelativePointer, POINTER_MAX,
    },
    config::ActiveRect,
    mouse::{
        MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT, MOUSE_BUTTON_WHEEL, MOUSE_TYPE_DOWN,
        MOUSE_TYPE_MASK, MOUSE_TYPE_MOVE, MOUSE_TYPE_MOVE_RELATIVE, MOUSE_TYPE_UP,
        MOUSE_TYPE_WHEEL,
    },
};
use base::message_proto::MouseEvent;
use hbb_common::{bail, ResultType};

const MAX_RELATIVE_REPORTS: i32 = 8;
const MAX_RELATIVE_DELTA: i32 = MAX_RELATIVE_REPORTS * 127;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Geometry {
    pub width: u32,
    pub height: u32,
    active: ActiveRect,
}

impl Geometry {
    pub fn new(width: u32, height: u32, active: Option<ActiveRect>) -> ResultType<Self> {
        let active = active.unwrap_or(ActiveRect {
            x: 0,
            y: 0,
            width,
            height,
        });
        if width > i32::MAX as u32
            || height > i32::MAX as u32
            || active.width == 0
            || active.height == 0
            || active
                .x
                .checked_add(active.width)
                .map_or(true, |end| end > width)
            || active
                .y
                .checked_add(active.height)
                .map_or(true, |end| end > height)
        {
            bail!("Invalid hardware KVM capture geometry");
        }
        Ok(Self {
            width,
            height,
            active,
        })
    }

    fn position(self, x: i32, y: i32) -> Option<AbsolutePosition> {
        fn axis(pixel: i32, origin: u32, extent: u32) -> Option<u16> {
            let pixel = u32::try_from(pixel).ok()?.checked_sub(origin)?;
            if pixel >= extent {
                return None;
            }
            if extent == 1 {
                return Some(0);
            }
            let denominator = u64::from(extent - 1);
            Some(
                ((u64::from(pixel) * u64::from(POINTER_MAX) + denominator / 2) / denominator)
                    as u16,
            )
        }
        AbsolutePosition::new(
            axis(x, self.active.x, self.active.width)?,
            axis(y, self.active.y, self.active.height)?,
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Input {
    Key {
        usage: u32,
        down: bool,
    },
    Move(AbsolutePosition),
    RelativeMove {
        x: i32,
        y: i32,
    },
    Button {
        button: u8,
        down: bool,
        position: Option<AbsolutePosition>,
    },
    Scroll(i8),
    ReleaseAll,
}

impl Input {
    pub fn mouse(event: &MouseEvent, geometry: Geometry) -> Option<Self> {
        let kind = event.mask & MOUSE_TYPE_MASK;
        let buttons = event.mask >> 3;
        let position = || geometry.position(event.x, event.y);
        match kind {
            MOUSE_TYPE_MOVE if buttons == 0 => position().map(Self::Move),
            MOUSE_TYPE_MOVE_RELATIVE if buttons == 0 => Some(Self::RelativeMove {
                x: event.x.clamp(-MAX_RELATIVE_DELTA, MAX_RELATIVE_DELTA),
                y: event.y.clamp(-MAX_RELATIVE_DELTA, MAX_RELATIVE_DELTA),
            }),
            MOUSE_TYPE_DOWN | MOUSE_TYPE_UP => {
                if !matches!(
                    buttons,
                    MOUSE_BUTTON_LEFT | MOUSE_BUTTON_RIGHT | MOUSE_BUTTON_WHEEL
                ) {
                    return None;
                }
                Some(Self::Button {
                    button: buttons as u8,
                    down: kind == MOUSE_TYPE_DOWN,
                    position: position(),
                })
            }
            MOUSE_TYPE_WHEEL if buttons == 0 && event.y != 0 => {
                Some(Self::Scroll(event.y.clamp(-127, 127) as i8))
            }
            _ => None,
        }
    }

    pub fn is_absolute_move(self) -> bool {
        matches!(self, Self::Move(_))
    }
}

#[derive(Default)]
pub(super) struct InputState {
    keyboard: KeyboardReport,
    buttons: u8,
    relative: bool,
}

impl InputState {
    pub fn send(
        &mut self,
        input: Input,
        chip: &mut Ch9329,
        still_owned: impl Fn() -> bool,
    ) -> ResultType<()> {
        match input {
            Input::ReleaseAll => {
                chip.neutralize()?;
                *self = Self::default();
            }
            Input::Key { usage, down } => {
                if self.keyboard.set_key(usage, down) {
                    chip.keyboard(self.keyboard)?;
                }
            }
            Input::Move(position) => {
                if self.relative && self.buttons != 0 {
                    return Ok(());
                }
                self.relative = false;
                self.send_absolute(chip, position, 0)?;
            }
            Input::RelativeMove { x, y } => {
                if !self.relative && self.buttons != 0 {
                    return Ok(());
                }
                self.relative = true;
                let mut x = x;
                let mut y = y;
                while (x != 0 || y != 0) && still_owned() {
                    let dx = x.clamp(-127, 127);
                    let dy = y.clamp(-127, 127);
                    self.send_relative(chip, dx as i8, dy as i8, 0)?;
                    x -= dx;
                    y -= dy;
                }
            }
            Input::Button {
                button,
                down,
                position,
            } => {
                let next = if down {
                    self.buttons | button
                } else {
                    self.buttons & !button
                };
                if next == self.buttons {
                    return Ok(());
                }
                if self.relative {
                    self.buttons = next;
                    self.send_relative(chip, 0, 0, 0)?;
                } else if let Some(position) =
                    position.or_else(|| if down { None } else { chip.absolute_position() })
                {
                    self.buttons = next;
                    self.send_absolute(chip, position, 0)?;
                }
            }
            Input::Scroll(steps) => {
                if self.relative {
                    self.send_relative(chip, 0, 0, steps)?;
                } else if let Some(position) = chip.absolute_position() {
                    self.send_absolute(chip, position, steps)?;
                }
            }
        }
        Ok(())
    }

    fn send_absolute(
        &self,
        chip: &mut Ch9329,
        position: AbsolutePosition,
        steps: i8,
    ) -> ResultType<()> {
        let Some(report) = AbsolutePointer::new(position, self.buttons, steps) else {
            bail!("Invalid hardware KVM absolute pointer state");
        };
        chip.absolute_pointer(report)
    }

    fn send_relative(&self, chip: &mut Ch9329, x: i8, y: i8, steps: i8) -> ResultType<()> {
        let Some(report) = RelativePointer::new(self.buttons, x, y, steps) else {
            bail!("Invalid hardware KVM relative pointer state");
        };
        chip.relative_pointer(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_active_picture_edges_and_excludes_bars() {
        let geometry = Geometry::new(
            1920,
            1080,
            Some(ActiveRect {
                x: 4,
                y: 8,
                width: 1912,
                height: 1064,
            }),
        )
        .unwrap();
        assert_eq!(geometry.position(4, 8), AbsolutePosition::new(0, 0));
        assert_eq!(
            geometry.position(1915, 1071),
            AbsolutePosition::new(4095, 4095)
        );
        assert_eq!(geometry.position(3, 8), None);
        assert_eq!(geometry.position(1916, 1071), None);
        assert_eq!(geometry.position(-1, 8), None);
        let one = Geometry::new(1, 1, None).unwrap();
        assert_eq!(one.position(0, 0), AbsolutePosition::new(0, 0));
    }
}
