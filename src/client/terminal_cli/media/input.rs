use crate::common::input::{
    MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT, MOUSE_BUTTON_WHEEL, MOUSE_TYPE_DOWN, MOUSE_TYPE_MOVE,
    MOUSE_TYPE_MOVE_RELATIVE, MOUSE_TYPE_UP, MOUSE_TYPE_WHEEL,
};
use base::message_proto::{
    hardware_kvm_input::Union, HardwareKvmInput, HardwareKvmKey, Message, MouseEvent,
};
use hbb_common::{anyhow::Context, bail, tokio::sync::mpsc, ResultType};
use std::io::{self, BufRead, Read};

type Commands = mpsc::Receiver<ResultType<Message>>;

// A pending console read must not keep the async runtime alive on disconnect.
pub(super) fn commands(width: u16, height: u16) -> io::Result<Commands> {
    let (tx, rx) = mpsc::channel(8);
    std::thread::Builder::new().spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            let mut line = String::new();
            let result = match stdin.by_ref().take(128).read_line(&mut line) {
                Ok(0) => break,
                Ok(_) if !line.ends_with('\n') => Err(hbb_common::anyhow::anyhow!(
                    "KVM commands must end in a newline and fit in 128 bytes"
                )),
                Ok(_) if line.trim() == "quit" => break,
                Ok(_) => parse(&line, width, height),
                Err(error) => Err(error.into()),
            };
            let failed = result.is_err();
            if tx.blocking_send(result).is_err() || failed {
                break;
            }
        }
    })?;
    Ok(rx)
}

pub(super) async fn next(commands: &mut Option<Commands>) -> ResultType<Option<Message>> {
    match commands {
        Some(rx) => rx.recv().await.transpose(),
        None => std::future::pending().await,
    }
}

fn parse(line: &str, width: u16, height: u16) -> ResultType<Message> {
    fn down(edge: &str) -> ResultType<bool> {
        match edge {
            "down" => Ok(true),
            "up" => Ok(false),
            _ => bail!("Expected down or up"),
        }
    }
    fn mouse(mask: i32, x: i32, y: i32) -> Union {
        Union::Mouse(MouseEvent {
            mask,
            x,
            y,
            ..Default::default()
        })
    }
    let position = |mask, x: &str, y: &str| -> ResultType<_> {
        let (x, y) = (x.parse::<u16>()?, y.parse::<u16>()?);
        if x >= width || y >= height {
            bail!("KVM coordinates outside video frame");
        }
        Ok(mouse(mask, x.into(), y.into()))
    };
    let words = line.split_ascii_whitespace().collect::<Vec<_>>();
    let command = match words.as_slice() {
        ["key", edge, code] => {
            let usage = match code.strip_prefix("0x") {
                Some(hex) => u8::from_str_radix(hex, 16),
                None => code.parse(),
            }
            .context("Expected a USB HID keyboard usage")?;
            if !matches!(usage, 0x04..=0xA4 | 0xB0..=0xDD | 0xE0..=0xE7) {
                bail!("Unsupported USB HID keyboard usage");
            }
            Union::Key(HardwareKvmKey {
                usage: 0x0007_0000 | u32::from(usage),
                down: down(edge)?,
                ..Default::default()
            })
        }
        ["move", x, y] => position(MOUSE_TYPE_MOVE, x, y)?,
        ["relative", x, y] => {
            let (x, y) = (x.parse()?, y.parse()?);
            if !(-1016..=1016).contains(&x) || !(-1016..=1016).contains(&y) {
                bail!("Relative movement exceeds eight HID reports");
            }
            mouse(MOUSE_TYPE_MOVE_RELATIVE, x, y)
        }
        ["button", edge, button, x, y] => {
            let button = match *button {
                "left" => MOUSE_BUTTON_LEFT,
                "right" => MOUSE_BUTTON_RIGHT,
                "middle" => MOUSE_BUTTON_WHEEL,
                _ => bail!("Expected left, right or middle"),
            };
            let kind = if down(edge)? {
                MOUSE_TYPE_DOWN
            } else {
                MOUSE_TYPE_UP
            };
            position(kind | (button << 3), x, y)?
        }
        ["wheel", steps] => {
            let steps = steps.parse()?;
            if steps == 0 || !(-127..=127).contains(&steps) {
                bail!("Expected a nonzero wheel movement from -127 to 127");
            }
            mouse(MOUSE_TYPE_WHEEL, 0, steps)
        }
        ["release"] => Union::ReleaseAll(true),
        _ => bail!("Expected key, move, relative, button, wheel, release or quit"),
    };
    let mut message = Message::new();
    message.set_hardware_kvm_input(HardwareKvmInput {
        union: Some(command),
        ..Default::default()
    });
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_send_only_bounded_hardware_input() {
        let key = parse("key down 0x04", 640, 480).unwrap();
        assert_eq!(key.hardware_kvm_input().key().usage, 0x0007_0004);
        assert!(key.hardware_kvm_input().key().down);
        let click = parse("button up left 639 479", 640, 480).unwrap();
        let mouse = click.hardware_kvm_input().mouse();
        assert_eq!((mouse.mask, mouse.x, mouse.y), (10, 639, 479));
        for line in [
            "key down 0x100",
            "move 640 0",
            "wheel -128",
            "relative 2 1017",
            "text hi",
        ] {
            assert!(parse(line, 640, 480).is_err());
        }
    }
}
